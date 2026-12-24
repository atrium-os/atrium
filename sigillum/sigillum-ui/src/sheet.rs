//! One sheet's state (sigillum.md §7.2, §7.3), with no I/O: messages from
//! `sigillumd` and the user's input in, [`Do`]s out.
//!
//! - The sheet's text comes from `sigillumd` (who asks comes from the
//!   kernel-verified label, the RP ID is the one the ceremony is bound to).
//! - A choice (a device, "use passcode") is a press: its activation token
//!   goes to frescod for purpose `IDENTITY` before `sigillumd` hears of it.
//!   Cancel and Escape need no token.
//! - A PIN or passcode is typed one byte at a time into locked-down memory
//!   (never a `String`) and drawn as bullets; Enter sends it.

use sigillum_proto::client::{CertPurpose, Purpose};
use sigillum_proto::driver::Pin;
use sigillum_proto::ui::{Choice, DeviceView, FromUi, Sheet, SheetKey, ToUi};
use zeroize::Zeroizing;

use crate::keymap::Key;

pub type Token = [u8; 16];

/// Longest PIN or passcode taken (CTAP 2.1 PINs are at most 63 bytes).
pub const MAX_SECRET: usize = 63;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// Pick a device, the passcode, or cancel.
    Choose,
    /// Asked the device; waiting for it (or for the user to touch it).
    Working { device: u64 },
    /// Asked Arca (a passkey on this device).
    Arca,
    Touch { device: u64 },
    Pin { device: u64, retries: u8 },
    Passcode,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Do {
    /// Spend `token` with frescod (purpose IDENTITY); then answer
    /// [`State::spent`] with the verdict.
    Spend { choice: Choice, token: Token },
    Send(FromUi),
    Redraw,
}

/// One row the user can pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub choice: Choice,
    pub label: String,
}

pub struct State {
    pub key: SheetKey,
    pub sheet: Sheet,
    pub rows: Vec<Row>,
    pub focus: usize,
    pub stage: Stage,
    secret: Zeroizing<Vec<u8>>,
    /// Shown under the title in the danger colour.
    pub notice: Option<&'static str>,
}

impl State {
    pub fn new(key: SheetKey, sheet: Sheet, devices: Vec<DeviceView>) -> State {
        let mut rows: Vec<Row> = Vec::new();
        match &sheet {
            Sheet::Register { platform, .. } => {
                if *platform {
                    rows.push(Row { choice: Choice::Platform, label: "Save a passkey on this device".into() });
                }
                rows.extend(devices.iter().map(|d| Row { choice: Choice::Device(d.id), label: format!("Use {}", d.name) }));
            }
            Sheet::Assert { passkeys, .. } => {
                // The user's passkeys first; the names are the site's words.
                rows.extend(passkeys.iter().map(|p| Row { choice: Choice::Passkey(p.id), label: format!("Passkey \u{201c}{}\u{201d}", if p.name.is_empty() { &p.display_name } else { &p.name }) }));
                rows.extend(devices.iter().map(|d| Row { choice: Choice::Device(d.id), label: format!("Use {}", d.name) }));
            }
            Sheet::Verify { key, purpose, .. } => {
                if !matches!(purpose, Purpose::ArcaSshSign { .. }) {
                    rows.push(Row { choice: Choice::Passcode, label: "Use your passcode".into() });
                }
                if *key {
                    rows.extend(devices.iter().map(|d| Row { choice: Choice::Device(d.id), label: format!("Use {}", d.name) }));
                }
            }
            Sheet::EnrolKey { .. } => rows.extend(devices.iter().map(|d| Row { choice: Choice::Device(d.id), label: format!("Add {}", d.name) })),
            Sheet::RemoveKey { .. } => rows.push(Row { choice: Choice::Passcode, label: "Remove with passcode".into() }),
            // Read from each certificate by sigillumd; quoted, as a name is.
            Sheet::Certificates { sign, certs, .. } => rows.extend(certs.iter().map(|c| Row {
                choice: Choice::Certificate(c.id),
                label: format!(
                    "{}\u{201c}{}\u{201d}, issued by \u{201c}{}\u{201d}, valid until {}",
                    if *sign { "Sign with " } else { "" },
                    c.subject,
                    c.issuer,
                    c.not_after
                ),
            })),
        }
        let notice = (rows.is_empty() || matches!(sheet, Sheet::Verify { key: true, .. }) && devices.is_empty()).then_some(match &sheet {
            Sheet::Verify { purpose: Purpose::ArcaSshSign { .. }, key: false, .. } => "Enroll a security key to use this SSH key",
            Sheet::Verify { purpose: Purpose::ArcaSshSign { .. }, .. } => "Plug in your security key",
            Sheet::Verify { .. } => "Plug in your security key, or use your passcode",
            Sheet::Certificates { .. } => "Plug in your token",
            _ => "Plug in your security key",
        });
        rows.push(Row { choice: Choice::Cancel, label: "Cancel".into() });
        State { key, sheet, rows, focus: 0, stage: Stage::Choose, secret: Zeroizing::new(Vec::new()), notice }
    }

    /// The title and the lines under it. Nothing an app wrote is a title:
    /// an account or item name is quoted secondary text.
    pub fn text(&self) -> (String, Vec<String>) {
        match &self.sheet {
            Sheet::Register { requester, rp_id, user_name, .. } => (
                "Create a passkey".into(),
                vec![format!("{requester} wants to create a passkey for {rp_id}"), format!("Account: \u{201c}{user_name}\u{201d}")],
            ),
            Sheet::Assert { requester, rp_id, .. } => ("Sign in with a passkey".into(), {
                let mut lines = vec![format!("{requester} wants to sign you in to")];
                // DNS names are ASCII. Keep every character visible, including the suffix.
                let chars: Vec<_> = rp_id.chars().collect();
                lines.extend(chars.chunks(30).map(|line| line.iter().collect::<String>()));
                lines
            }),
            Sheet::Verify { requester, user, purpose, .. } => {
                let why = match purpose {
                    Purpose::ArcaItem { description } => format!("to use \u{201c}{description}\u{201d}"),
                    Purpose::ArcaSshSign { description } => format!("to sign with SSH key “{description}”"),
                    Purpose::Unlock => "to unlock".into(),
                    Purpose::Admin => "to change a system setting".into(),
                    Purpose::Crossing { from, to, kind } => {
                        let p = |s: &str| if s == "personal" { "Personal".to_string() } else { s.to_string() };
                        if kind == "printers" {
                            format!("to let {} use {} printers", p(from), p(to))
                        } else {
                            format!("to let {} send {kind} to {}", p(from), p(to))
                        }
                    }
                    Purpose::SharePrinter { printer } => {
                        return (
                            "Confirm it’s you".into(),
                            vec![
                                format!("{requester} asks to share with every persona"),
                                format!("Printer: “{printer}”"),
                                format!("User: {user}"),
                            ],
                        );
                    }
                    Purpose::Backup { restore, persona, folder, when, into } => {
                        let p = if persona == "personal" { "Personal".to_string() } else {
                            let mut c = persona.chars();
                            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
                        };
                        let what = if *restore {
                            format!("to restore {p}\u{2019}s \u{201c}{folder}\u{201d} into the new folder \u{201c}{into}\u{201d}")
                        } else {
                            format!("to delete a backup of {p}\u{2019}s \u{201c}{folder}\u{201d}")
                        };
                        return (
                            "Confirm it\u{2019}s you".into(),
                            vec![format!("{requester} asks {what}"), format!("Backed up {when}"), format!("User: {user}")],
                        );
                    }
                    Purpose::BackupHome { persona, folders, disk, when } => {
                        let p = if persona == "personal" { "Personal".to_string() } else {
                            let mut c = persona.chars();
                            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
                        };
                        return (
                            "Confirm it\u{2019}s you".into(),
                            vec![
                                format!("{requester} asks to put {p}\u{2019}s files from \u{201c}{disk}\u{201d} back in {folders}"),
                                format!("Backed up {when}"),
                                format!("User: {user}"),
                            ],
                        );
                    }
                    Purpose::RemovePersona { name } => {
                        let mut c = name.chars();
                        let n: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
                        format!("to remove {n} and delete its apps\u{2019} data")
                    }
                };
                ("Confirm it\u{2019}s you".into(), vec![format!("{requester} asks {why}"), format!("User: {user}")])
            }
            Sheet::EnrolKey { requester, user, name } => (
                "Add a security key".into(),
                vec![format!("{requester} asks to add a security key for {user}"), format!("Name: \u{201c}{name}\u{201d}"), "Your passcode first, then the key\u{2019}s PIN and a touch.".into()],
            ),
            Sheet::RemoveKey { requester, user, name } => (
                "Remove security key".into(),
                vec![format!("{requester} asks to remove \u{201c}{name}\u{201d} for {user}"), "Confirm with your passcode.".into()],
            ),
            Sheet::Certificates { requester, purpose, sign, certs } => {
                let mut lines = match purpose {
                    CertPurpose::TlsClient { host, port } => {
                        let at = if *port == 443 { host.clone() } else { format!("{host}:{port}") };
                        if *sign {
                            vec![format!("{requester} asks your token to sign you in to {at}")]
                        } else {
                            vec![format!("{at} asks {requester} for a certificate")]
                        }
                    }
                    CertPurpose::MailSign { from } => {
                        if *sign {
                            vec![format!("{requester} asks your token to sign a message from {from}")]
                        } else {
                            vec![format!("{requester} asks which certificate signs mail from {from}")]
                        }
                    }
                };
                if let Some(t) = certs.first().map(|c| &c.token).filter(|t| !t.is_empty()) {
                    lines.push(format!("Token: {t}"));
                }
                let title = if *sign { "Sign with your certificate" } else { "Choose a certificate" };
                (title.into(), lines)
            }
        }
    }

    /// How many bullets to draw.
    pub fn bullets(&self) -> usize {
        self.secret.len()
    }

    pub fn takes_secret(&self) -> bool {
        matches!(self.stage, Stage::Pin { .. } | Stage::Passcode)
    }

    /// A message from `sigillumd` about this sheet.
    pub fn from_broker(&mut self, m: &ToUi) -> Vec<Do> {
        match *m {
            ToUi::AskPin { device, retries, wrong, .. } => {
                self.secret.clear();
                self.notice = match (wrong, retries) {
                    (_, 1) => Some("Last try: one more wrong PIN locks the key."),
                    (true, _) => Some("Wrong PIN. Try again."),
                    (false, _) => None,
                };
                self.stage = Stage::Pin { device, retries };
            }
            ToUi::Touch { device, .. } => self.stage = Stage::Touch { device },
            ToUi::AskPasscode { wrong, .. } => {
                self.secret.clear();
                self.notice = wrong.then_some("Wrong passcode. Try again.");
                self.stage = Stage::Passcode;
            }
            ToUi::Show { .. } | ToUi::Close { .. } => return Vec::new(),
        }
        vec![Do::Redraw]
    }

    fn cancel(&mut self) -> Vec<Do> {
        self.secret.clear();
        vec![Do::Send(FromUi::Press { key: self.key, choice: Choice::Cancel, activation_ok: true })]
    }

    fn pick(&mut self, i: usize, token: Token) -> Vec<Do> {
        let Some(row) = self.rows.get(i) else { return Vec::new() };
        if row.choice == Choice::Cancel {
            return self.cancel();
        }
        if self.stage != Stage::Choose {
            return Vec::new();
        }
        vec![Do::Spend { choice: row.choice, token }]
    }

    /// frescod's verdict on a press spent for `choice`.
    pub fn spent(&mut self, choice: Choice, ok: bool) -> Vec<Do> {
        if !ok {
            self.notice = Some("The sheet was covered or moved. Press again.");
            return vec![Do::Redraw];
        }
        self.notice = None;
        match choice {
            Choice::Device(device) => self.stage = Stage::Working { device },
            Choice::Platform | Choice::Passkey(_) => self.stage = Stage::Arca,
            // The token's driver works; a PIN request may follow.
            Choice::Certificate(_) => self.stage = Stage::Working { device: 0 },
            _ => {}
        }
        vec![Do::Send(FromUi::Press { key: self.key, choice, activation_ok: true }), Do::Redraw]
    }

    /// A click on row `i` (from the layout), with its token.
    pub fn click(&mut self, i: usize, token: Token) -> Vec<Do> {
        self.focus = clamp_row_index(i, self.rows.len());
        self.pick(i, token)
    }

    pub fn key(&mut self, k: Key, token: Token) -> Vec<Do> {
        if k == Key::Escape {
            return self.cancel();
        }
        if self.takes_secret() {
            match k {
                Key::Char(c) if can_push_secret_byte(self.secret.len(), c) => self.secret.push(c),
                Key::Backspace => {
                    self.secret.pop();
                }
                Key::Enter if !self.secret.is_empty() => {
                    let secret = Pin(Zeroizing::new(std::mem::take(&mut *self.secret)));
                    let msg = match self.stage {
                        Stage::Pin { device, .. } => {
                            self.stage = Stage::Working { device };
                            FromUi::Pin { key: self.key, pin: secret }
                        }
                        _ => {
                            self.stage = Stage::Choose;
                            FromUi::Passcode { key: self.key, passcode: secret }
                        }
                    };
                    self.notice = None;
                    return vec![Do::Send(msg), Do::Redraw];
                }
                _ => return Vec::new(),
            }
            return vec![Do::Redraw];
        }
        let n = self.rows.len();
        match k {
            Key::Down | Key::Tab { back: false } => self.focus = step_row_focus(self.focus, n, true),
            Key::Up | Key::Tab { back: true } => self.focus = step_row_focus(self.focus, n, false),
            Key::Enter => return self.pick(self.focus, token),
            _ => return Vec::new(),
        }
        vec![Do::Redraw]
    }
}

#[inline]
pub(crate) fn clamp_row_index(i: usize, len: usize) -> usize {
    if len == 0 { 0 } else { i.min(len - 1) }
}

#[inline]
pub(crate) fn can_push_secret_byte(cur_len: usize, byte: u8) -> bool {
    cur_len < MAX_SECRET && byte != 0
}

#[inline]
pub(crate) fn step_row_focus(focus: usize, len: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let cur = focus.min(len - 1);
    if forward {
        if cur + 1 >= len { 0 } else { cur + 1 }
    } else if cur == 0 {
        len - 1
    } else {
        cur - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Token = [7; 16];

    fn assert_sheet() -> State {
        State::new(
            4,
            Sheet::Assert { requester: "Navigator".into(), rp_id: "example.com".into(), passkeys: vec![] },
            vec![DeviceView { id: 9, name: "YubiKey 5".into() }],
        )
    }

    #[test]
    fn a_device_choice_is_spent_before_sigillumd_hears_of_it() {
        let mut s = assert_sheet();
        assert_eq!(s.rows[0].label, "Use YubiKey 5");
        assert_eq!(s.text().1, ["Navigator wants to sign you in to", "example.com"]);
        assert_eq!(s.click(0, T), vec![Do::Spend { choice: Choice::Device(9), token: T }]);
        assert_eq!(s.spent(Choice::Device(9), false), vec![Do::Redraw]);
        assert!(s.notice.is_some(), "a refused press says so and sends nothing");
        let d = s.spent(Choice::Device(9), true);
        assert_eq!(d[0], Do::Send(FromUi::Press { key: 4, choice: Choice::Device(9), activation_ok: true }));
        assert_eq!(s.stage, Stage::Working { device: 9 });
        // A second press while working sends nothing.
        assert!(s.click(0, T).is_empty());
    }

    #[test]
    fn pin_is_typed_as_bytes_and_sent_on_enter() {
        let mut s = assert_sheet();
        s.from_broker(&ToUi::AskPin { key: 4, device: 9, retries: 8, wrong: false });
        assert!(s.notice.is_none());
        for c in b"4711" {
            s.key(Key::Char(*c), [0; 16]);
        }
        s.key(Key::Backspace, [0; 16]);
        s.key(Key::Char(b'2'), [0; 16]);
        assert_eq!(s.bullets(), 4);
        let d = s.key(Key::Enter, T);
        match &d[0] {
            Do::Send(FromUi::Pin { key: 4, pin }) => assert_eq!(&pin.0[..], b"4712"),
            other => panic!("{other:?}"),
        }
        assert_eq!(s.bullets(), 0);
        // Wrong PIN: asked again, with a notice.
        s.from_broker(&ToUi::AskPin { key: 4, device: 9, retries: 7, wrong: true });
        assert!(s.notice.is_some());
        assert!(s.key(Key::Enter, T).is_empty(), "nothing typed, nothing sent");
    }

    #[test]
    fn escape_cancels_without_a_token_and_wipes_the_pin() {
        let mut s = assert_sheet();
        s.from_broker(&ToUi::AskPin { key: 4, device: 9, retries: 8, wrong: false });
        s.key(Key::Char(b'1'), [0; 16]);
        assert_eq!(s.key(Key::Escape, [0; 16]), vec![Do::Send(FromUi::Press { key: 4, choice: Choice::Cancel, activation_ok: true })]);
        assert_eq!(s.bullets(), 0);
    }

    #[test]
    fn arca_passkeys_come_before_security_keys() {
        use sigillum_proto::ui::PasskeyView;
        let pk = PasskeyView { id: [7; 16], name: "alice@example.com".into(), display_name: "Alice".into() };
        let mut s = State::new(5, Sheet::Assert { requester: "Navigator".into(), rp_id: "example.com".into(), passkeys: vec![pk] }, vec![DeviceView { id: 9, name: "Key".into() }]);
        assert_eq!(s.rows.iter().map(|r| r.choice).collect::<Vec<_>>(), vec![Choice::Passkey([7; 16]), Choice::Device(9), Choice::Cancel]);
        assert_eq!(s.rows[0].label, "Passkey \u{201c}alice@example.com\u{201d}");
        assert!(s.notice.is_none());
        assert_eq!(s.click(0, T), vec![Do::Spend { choice: Choice::Passkey([7; 16]), token: T }]);
        s.spent(Choice::Passkey([7; 16]), true);
        assert_eq!(s.stage, Stage::Arca);

        let s = State::new(6, Sheet::Register { requester: "Navigator".into(), rp_id: "a.com".into(), user_name: "x".into(), platform: true }, vec![]);
        assert_eq!(s.rows[0].choice, Choice::Platform);
        assert!(s.notice.is_none(), "saving on this device needs no key");
    }

    #[test]
    fn no_device_says_plug_one_in() {
        let s = State::new(1, Sheet::Register { requester: "Navigator".into(), rp_id: "a.com".into(), user_name: "x".into(), platform: false }, vec![]);
        assert_eq!(s.rows.len(), 1);
        assert!(s.notice.is_some());
    }

    #[test]
    fn a_backup_sheet_says_what_where_and_when() {
        let sheet = |restore: bool, into: &str| State::new(
            3,
            Sheet::Verify {
                requester: "Backup".into(),
                user: "alice".into(),
                purpose: Purpose::Backup { restore, persona: "work".into(), folder: "Documents".into(), when: "22 Dec 2026, 14:05".into(), into: into.into() },
                key: false,
            },
            vec![],
        );
        let (_, lines) = sheet(true, "Documents 2").text();
        assert_eq!(lines[0], "Backup asks to restore Work\u{2019}s \u{201c}Documents\u{201d} into the new folder \u{201c}Documents 2\u{201d}");
        assert_eq!(lines[1], "Backed up 22 Dec 2026, 14:05");
        let (_, lines) = sheet(false, "").text();
        assert_eq!(lines[0], "Backup asks to delete a backup of Work\u{2019}s \u{201c}Documents\u{201d}");
        let home = State::new(
            3,
            Sheet::Verify {
                requester: "Backup".into(),
                user: "alice".into(),
                purpose: Purpose::BackupHome { persona: "work".into(), folders: "Documents, Pictures".into(), disk: "Passport".into(), when: "22 Dec 2026, 14:05".into() },
                key: false,
            },
            vec![],
        );
        let (_, lines) = home.text();
        assert_eq!(lines[0], "Backup asks to put Work\u{2019}s files from \u{201c}Passport\u{201d} back in Documents, Pictures");
        assert_eq!(lines[1], "Backed up 22 Dec 2026, 14:05");
    }

    #[test]
    fn verify_offers_the_passcode_and_quotes_the_item() {
        let mut s = State::new(
            2,
            Sheet::Verify { requester: "Arca".into(), user: "alice".into(), purpose: Purpose::ArcaItem { description: "Bank".into() }, key: false },
            vec![DeviceView { id: 9, name: "Key".into() }],
        );
        assert_eq!(s.rows[0].choice, Choice::Passcode);
        assert_eq!(s.text().1[0], "Arca asks to use \u{201c}Bank\u{201d}");
        assert_eq!(s.key(Key::Enter, T), vec![Do::Spend { choice: Choice::Passcode, token: T }]);
        s.spent(Choice::Passcode, true);
        s.from_broker(&ToUi::AskPasscode { key: 2, wrong: false });
        s.key(Key::Char(b'p'), [0; 16]);
        assert!(matches!(&s.key(Key::Enter, T)[0], Do::Send(FromUi::Passcode { key: 2, .. })));
    }

    #[test]
    fn certificates_are_listed_and_the_pin_says_when_it_is_the_last_try() {
        use sigillum_proto::ui::CertView;
        let cv = CertView { id: 0, subject: "Asha Rao".into(), issuer: "Capricorn CA".into(), not_after: "2027-03-01".into(), token: "InnaitKey DSC".into() };
        let purpose = CertPurpose::TlsClient { host: "portal.example.in".into(), port: 443 };
        let mut s = State::new(3, Sheet::Certificates { requester: "Navigator".into(), purpose: purpose.clone(), sign: true, certs: vec![cv] }, vec![]);
        assert_eq!(s.text().0, "Sign with your certificate");
        assert_eq!(s.text().1, ["Navigator asks your token to sign you in to portal.example.in", "Token: InnaitKey DSC"]);
        assert_eq!(s.rows[0].label, "Sign with \u{201c}Asha Rao\u{201d}, issued by \u{201c}Capricorn CA\u{201d}, valid until 2027-03-01");
        assert_eq!(s.click(0, T), vec![Do::Spend { choice: Choice::Certificate(0), token: T }]);
        s.spent(Choice::Certificate(0), true);
        s.from_broker(&ToUi::AskPin { key: 3, device: 5, retries: 255, wrong: false });
        assert!(s.notice.is_none() && s.takes_secret());
        s.from_broker(&ToUi::AskPin { key: 3, device: 5, retries: 255, wrong: true });
        assert_eq!(s.notice, Some("Wrong PIN. Try again."));
        s.from_broker(&ToUi::AskPin { key: 3, device: 5, retries: 1, wrong: true });
        assert!(s.notice.unwrap().starts_with("Last try"));

        let s = State::new(4, Sheet::Certificates { requester: "Navigator".into(), purpose, sign: false, certs: vec![] }, vec![]);
        assert_eq!(s.notice, Some("Plug in your token"));
        assert_eq!(s.text().1, ["portal.example.in asks Navigator for a certificate"]);
    }

    #[test]
    fn an_enrolled_key_is_offered_beside_the_passcode_and_enrolling_lists_keys() {
        let key = DeviceView { id: 9, name: "YubiKey FIDO+CCID".into() };
        let v = |k| Sheet::Verify { requester: "Lock screen".into(), user: "alice".into(), purpose: Purpose::Unlock, key: k };
        let s = State::new(1, v(true), vec![key.clone()]);
        assert_eq!(s.rows.iter().map(|r| r.choice).collect::<Vec<_>>(), [Choice::Passcode, Choice::Device(9), Choice::Cancel]);
        assert!(s.notice.is_none());
        let s = State::new(1, v(true), vec![]);
        assert_eq!(s.notice, Some("Plug in your security key, or use your passcode"));
        let s = State::new(1, v(false), vec![key.clone()]);
        assert_eq!(s.rows.len(), 2, "no key enrolled: passcode and cancel only");

        let mut s = State::new(2, Sheet::EnrolKey { requester: "Lock screen".into(), user: "alice".into(), name: "Blue key".into() }, vec![key]);
        assert_eq!(s.text().0, "Add a security key");
        assert_eq!(s.rows[0].label, "Add YubiKey FIDO+CCID");
        assert_eq!(s.click(0, T), vec![Do::Spend { choice: Choice::Device(9), token: T }]);
        s.spent(Choice::Device(9), true);
        s.from_broker(&ToUi::AskPasscode { key: 2, wrong: false });
        assert!(s.takes_secret(), "the passcode comes first");

        let mut rm = State::new(3, Sheet::RemoveKey { requester: "org.atrium.curia".into(), user: "alice".into(), name: "Blue key".into() }, vec![]);
        assert_eq!(rm.text().0, "Remove security key");
        assert!(rm.notice.is_none());
        assert_eq!(rm.rows.iter().map(|r| r.choice).collect::<Vec<_>>(), [Choice::Passcode, Choice::Cancel]);
        assert_eq!(rm.click(0, T), vec![Do::Spend { choice: Choice::Passcode, token: T }]);
        rm.spent(Choice::Passcode, true);
        rm.from_broker(&ToUi::AskPasscode { key: 3, wrong: false });
        assert!(rm.takes_secret(), "remove requires passcode confirmation");
    }

    #[test]
    fn keyboard_moves_focus_around_the_rows() {
        let mut s = assert_sheet();
        s.key(Key::Down, [0; 16]);
        assert_eq!(s.focus, 1);
        assert_eq!(s.key(Key::Enter, [0; 16]), vec![Do::Send(FromUi::Press { key: 4, choice: Choice::Cancel, activation_ok: true })]);
        s.key(Key::Down, [0; 16]);
        assert_eq!(s.focus, 0, "wraps");
    }
}

#[cfg(test)]
mod w19_tests {
    use super::*;

    #[test]
    fn focus_and_secret_helpers_reject_zero_len_nul_and_overflow() {
        assert_eq!(clamp_row_index(10, 0), 0);
        assert_eq!(clamp_row_index(10, 3), 2);
        assert_eq!(step_row_focus(0, 0, true), 0);
        assert_eq!(step_row_focus(usize::MAX, 4, true), 0);
        assert_eq!(step_row_focus(0, 4, false), 3);
        assert!(!can_push_secret_byte(MAX_SECRET, b'1'));
        assert!(!can_push_secret_byte(0, 0));
        assert!(can_push_secret_byte(0, b'1'));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_clamp_row_index_bounds() {
        let i: usize = kani::any();
        let len: usize = kani::any();
        let clamped = clamp_row_index(i, len);
        if len == 0 {
            assert_eq!(clamped, 0);
        } else {
            assert!(clamped < len);
        }
    }

    #[kani::proof]
    fn verify_step_row_focus_bounds() {
        let focus: usize = kani::any();
        let len: usize = kani::any();
        let fwd: bool = kani::any();
        let next = step_row_focus(focus, len, fwd);
        if len == 0 {
            assert_eq!(next, 0);
        } else {
            assert!(next < len);
        }
    }

    #[kani::proof]
    fn verify_secret_byte_admission_bounded() {
        let len: usize = kani::any();
        let b: u8 = kani::any();
        if can_push_secret_byte(len, b) {
            assert!(len < MAX_SECRET);
            assert!(b != 0);
        }
    }
}
