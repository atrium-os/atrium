//! The trusted S/MIME provisioning sheet. Only this process receives the
//! picked files, and only arcad gets the private-key bytes.

use std::collections::HashMap;
use std::io;
use std::os::fd::OwnedFd;
use std::time::Duration;

use arca_store::{model::caps, secret::LockedBuf};
use fresco_client::{Connection, Event};
use limen::client::{Child, Parent};
use limen::picker::{Filter, ToChild, ToParent};
use limen::proto::{ChildEvent, EmbedId, ParentEvent, WindowToken};
use limen::smime_provision::Outcome;
use pergola::theme::{icon, space, Semantic};
use pergola::widgets::phosphor;
use portcullis_peer::AppRegistry;

use crate::arca::{Arcad, Error};
use crate::gate::Frescod;
use crate::smime::read_checked_der;
use crate::view::{open_icon_font, Font, Px, Rect};

const ROLE: &str = "smime-provision";
const WIDTH: u32 = 680;
const HEIGHT: u32 = 520;
const POLL: Duration = Duration::from_millis(12);

#[derive(PartialEq, Eq)]
struct Identity {
    user: String,
    publisher: [u8; 32],
    persona: Option<String>,
}

impl Identity {
    fn resolve(registry: &str, uid: u32) -> Option<Self> {
        let registry = AppRegistry::load(registry).ok()?;
        let (user, app) = registry.resolve(uid)?;
        let publisher = registry.publisher(uid)??;
        if app != "org.atrium.mail" || publisher == arcad::label::UNSIGNED_PUBLISHER {
            return None;
        }
        Some(Self {
            user: user.into(),
            publisher,
            persona: registry.persona(uid)?.map(str::to_owned),
        })
    }
}

#[derive(Clone, Copy)]
enum Input {
    Certificate,
    Key,
}

impl Input {
    fn title(self) -> &'static str {
        match self {
            Self::Certificate => "Choose DER certificate",
            Self::Key => "Choose PKCS#8 private key",
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Certificate => arcad::proto::SMIME_CERT_MAX,
            Self::Key => caps::VALUE,
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Pick(Input),
    Install,
    Cancel,
}

struct Pick {
    embed: EmbedId,
    input: Input,
    fd: Option<OwnedFd>,
}

struct Sheet {
    win: Connection,
    window: u32,
    token: WindowToken,
    owner: u32,
    identity: Identity,
    scoped: bool,
    certificate: Option<LockedBuf>,
    key: Option<LockedBuf>,
    pick: Option<Pick>,
    note: &'static str,
    font: Font,
    icon_font: Option<u32>,
    focus: usize,
    width: f32,
    height: f32,
    scale: f32,
    text_scale: f32,
    dark: bool,
    dirty: bool,
    finished: bool,
}

type OpenWindow = fn(&str, u32, u32, &str) -> io::Result<(Connection, u32, WindowToken)>;

impl Sheet {
    fn open(
        fresco: &str,
        open_window: OpenWindow,
        owner: u32,
        identity: Identity,
    ) -> io::Result<Self> {
        let (mut win, window, token) =
            open_window(fresco, WIDTH, HEIGHT, "Arca · Add S/MIME identity")?;
        let font = Font::open(&mut win);
        let icon_font = open_icon_font(&mut win);
        let scale = win.window_scale(window);
        let appearance = win.appearance().ok();
        Ok(Self {
            win,
            window,
            token,
            owner,
            identity,
            font,
            icon_font,
            scale,
            scoped: false,
            certificate: None,
            key: None,
            pick: None,
            width: WIDTH as f32,
            height: HEIGHT as f32,
            focus: 0,
            note: "",
            text_scale: appearance.as_ref().map_or(1.0, |a| a.text_scale()),
            dark: appearance.is_some_and(|a| a.scheme == fresco_protocol::APPEARANCE_DARK),
            dirty: true,
            finished: false,
        })
    }

    fn clear(&mut self, picker: &mut Parent) {
        if let Some(pick) = self.pick.take() {
            let _ = picker.detach(pick.embed);
        }
        self.key = None;
        self.certificate = None;
    }

    fn can_install(&self) -> bool {
        self.scoped && self.certificate.is_some() && self.key.is_some()
    }

    fn actions(&self) -> [(Action, Rect, &'static str, bool); 4] {
        sheet_actions(self.width, self.height, self.scoped, self.can_install())
    }

    fn draw(&mut self) -> io::Result<()> {
        let params = SheetRender {
            persona: self.identity.persona.as_deref(),
            scoped: self.scoped,
            has_certificate: self.certificate.is_some(),
            has_key: self.key.is_some(),
            note: self.note,
            font: self.font,
            icon_font: self.icon_font,
            focus: self.focus,
            width: self.width,
            height: self.height,
            scale: self.scale,
            text_scale: self.text_scale,
            dark: self.dark,
        };
        render_sheet(&mut self.win, &params)
    }

    fn start_pick(
        &mut self,
        input: Input,
        picker: &mut Parent,
        sheet: EmbedId,
    ) -> Result<(), limen::client::Error> {
        let embed = picker.request_smime_picker(sheet, self.token)?;
        let filter = Filter {
            title: input.title().into(),
            ..Filter::file()
        };
        let start = picker
            .send(embed, ToChild::Open(filter).encode())
            .and_then(|()| picker.place(embed, Some([0.0, 0.0, 640.0, 440.0])));
        if start.is_err() {
            let _ = picker.detach(embed);
        }
        start?;
        self.pick = Some(Pick {
            embed,
            input,
            fd: None,
        });
        self.note = "";
        Ok(())
    }

    fn finish_pick(&mut self, picker: &mut Parent, done: bool) {
        let Some(pick) = self.pick.take() else { return };
        let _ = picker.detach(pick.embed);
        if done {
            let input = pick
                .fd
                .ok_or(Error::Malformed)
                .and_then(|fd| read_checked_der(fd.into(), pick.input.limit()));
            match input {
                Ok(data) => match pick.input {
                    Input::Certificate => self.certificate = Some(data),
                    Input::Key => self.key = Some(data),
                },
                Err(_) => self.note = "Arca couldn’t read the selected file.",
            }
        }
        self.dirty = true;
    }

    fn install(&mut self, arcad: &Arcad, registry: &str) -> Outcome {
        let (Some(certificate), Some(key)) = (self.certificate.take(), self.key.take()) else {
            return Outcome::Failed;
        };
        if !self.scoped || Identity::resolve(registry, self.owner).as_ref() != Some(&self.identity)
        {
            return Outcome::Failed;
        }
        match arcad.provision_smime(
            &self.identity.user,
            self.identity.persona.as_deref().unwrap_or(""),
            "Mail S/MIME identity",
            &certificate,
            &key,
        ) {
            Ok(fingerprint) => Outcome::Provisioned { fingerprint },
            Err(error) if error.locked() => Outcome::Locked,
            Err(_) => Outcome::Failed,
        }
    }

    fn step(&mut self, id: EmbedId, service: &mut Service) -> Result<Option<Outcome>, io::Error> {
        if self.finished {
            return Ok(None);
        }
        for _ in 0..32 {
            let Some(event) = self.win.poll_event()? else {
                break;
            };
            let request = match event {
                Event::Resized {
                    width,
                    height,
                    scale,
                    ..
                } => {
                    self.width = width;
                    self.height = height;
                    self.scale = scale.max(0.01);
                    self.dirty = true;
                    None
                }
                Event::Appearance(a) => {
                    self.dark = a.scheme == fresco_protocol::APPEARANCE_DARK;
                    self.text_scale = a.text_scale();
                    self.dirty = true;
                    None
                }
                Event::CloseRequested { .. }
                | Event::Key {
                    hid_usage: 0x29,
                    pressed: true,
                    ..
                } => {
                    return Ok(Some(Outcome::Cancelled));
                }
                Event::Key {
                    hid_usage: 0x2b,
                    pressed: true,
                    modifiers,
                    ..
                } if self.pick.is_none() => {
                    let shift = matches!(
                        crate::keymap::decode(0x2b, modifiers),
                        crate::keymap::Key::Tab { back: true }
                    );
                    let actions = self.actions();
                    for _ in 0..actions.len() {
                        self.focus = (self.focus + if shift { actions.len() - 1 } else { 1 })
                            % actions.len();
                        if actions[self.focus].3 {
                            break;
                        }
                    }
                    self.dirty = true;
                    None
                }
                Event::Key {
                    hid_usage: 0x28 | 0x58,
                    pressed: true,
                    activation,
                    ..
                } => {
                    let (action, _, _, enabled) = self.actions()[self.focus];
                    enabled.then_some((action, activation))
                }
                Event::PointerButton {
                    x,
                    y,
                    pressed: true,
                    activation,
                    ..
                } => self
                    .actions()
                    .into_iter()
                    .find(|(_, r, _, enabled)| *enabled && r.contains(x, y))
                    .map(|(action, _, _, _)| (action, activation)),
                _ => None,
            };
            let Some((action, press)) = request else {
                continue;
            };
            if self.pick.is_some() {
                continue;
            }
            if matches!(action, Action::Cancel) {
                return Ok(Some(Outcome::Cancelled));
            }
            if service.gate.approve(press, service.uid) != Ok(self.window) {
                self.note = "Wait until the sheet is fully visible and try again.";
                self.dirty = true;
                continue;
            }
            match action {
                Action::Pick(input) => {
                    if self.start_pick(input, &mut service.picker, id).is_err() {
                        self.note = "Arca couldn’t open the file picker.";
                    }
                    self.dirty = true;
                }
                Action::Install => {
                    return Ok(Some(self.install(&service.arcad, &service.registry)))
                }
                Action::Cancel => unreachable!(),
            }
        }
        if self.dirty {
            self.draw()?;
            self.dirty = false;
        }
        Ok(None)
    }
}

struct Service {
    child: Child,
    picker: Parent,
    arcad: Arcad,
    gate: Frescod,
    uid: u32,
    registry: String,
}

impl Service {
    fn finish(&mut self, sheets: &mut HashMap<EmbedId, Sheet>, id: EmbedId, outcome: Outcome) {
        if let Some(sheet) = sheets.get_mut(&id) {
            sheet.clear(&mut self.picker);
            sheet.finished = true;
        }
        let _ = self.child.emit(id, outcome.encode());
    }

    fn run(&mut self, fresco: &str, open_window: OpenWindow) -> Result<(), limen::client::Error> {
        let mut sheets = HashMap::new();
        loop {
            let wait = if sheets.is_empty() {
                Duration::from_millis(250)
            } else {
                POLL
            };
            match self.child.poll(wait)? {
                Some(ChildEvent::Attach {
                    embed,
                    role,
                    parent_app,
                    parent_uid,
                }) if role == ROLE && parent_app == "org.atrium.mail" => {
                    let sheet =
                        Identity::resolve(&self.registry, parent_uid).and_then(|identity| {
                            Sheet::open(fresco, open_window, parent_uid, identity).ok()
                        });
                    if let Some(sheet) = sheet {
                        if self.child.ready(embed, sheet.token).is_ok() {
                            sheets.insert(embed, sheet);
                        }
                    } else {
                        self.finish(&mut sheets, embed, Outcome::Failed);
                    }
                }
                Some(ChildEvent::ParentPersona { embed, persona }) => {
                    if let Some(sheet) = sheets.get_mut(&embed) {
                        sheet.scoped = sheet.identity.persona == persona;
                        sheet.dirty = true;
                    }
                }
                Some(ChildEvent::Suspended { embed }) => {
                    if let Some(sheet) = sheets.get_mut(&embed) {
                        sheet.clear(&mut self.picker);
                        sheet.note = "";
                        sheet.dirty = true;
                    }
                }
                Some(ChildEvent::Detaching { embed }) => {
                    if let Some(mut sheet) = sheets.remove(&embed) {
                        sheet.clear(&mut self.picker);
                        let _ = sheet.win.window_destroy(sheet.window);
                    }
                }
                _ => {}
            }
            for _ in 0..32 {
                let Some(event) = self.picker.poll(Duration::ZERO)? else {
                    break;
                };
                let (id, fd, done, failed) = match event {
                    ParentEvent::MessageFd { embed, bytes } => {
                        let file = self.picker.take_fd();
                        let valid = matches!(
                            ToParent::decode(&bytes),
                            Some(ToParent::File { write: false, .. })
                        );
                        (embed, if valid { file } else { None }, false, !valid)
                    }
                    ParentEvent::Message { embed, bytes } => (
                        embed,
                        None,
                        matches!(ToParent::decode(&bytes), Some(ToParent::Done { files: 1 })),
                        true,
                    ),
                    ParentEvent::ChildLost { embed } | ParentEvent::Detached { embed } => {
                        (embed, None, false, true)
                    }
                    _ => continue,
                };
                if let Some(sheet) = sheets
                    .values_mut()
                    .find(|s| s.pick.as_ref().is_some_and(|p| p.embed == id))
                {
                    if done || failed {
                        sheet.finish_pick(&mut self.picker, done);
                    } else if let Some(pick) = sheet.pick.as_mut() {
                        pick.fd = fd;
                    }
                }
            }
            let mut outcomes = Vec::new();
            for (&id, sheet) in &mut sheets {
                match sheet.step(id, self) {
                    Ok(Some(outcome)) => outcomes.push((id, outcome)),
                    Ok(None) => {}
                    Err(_) => outcomes.push((id, Outcome::Failed)),
                }
            }
            for (id, outcome) in outcomes {
                self.finish(&mut sheets, id, outcome);
            }
        }
    }
}

pub fn serve(
    limen: String,
    fresco: String,
    registry: String,
    arcad: String,
    activation: String,
    open_window: OpenWindow,
) {
    std::thread::spawn(move || loop {
        let run = || {
            let mut service = Service {
                child: Child::provider(&limen, ROLE)?,
                picker: Parent::at(&limen)?,
                arcad: Arcad::new(&arcad),
                gate: Frescod::new(&activation),
                // SAFETY: getuid cannot fail.
                uid: unsafe { libc::getuid() },
                registry: registry.clone(),
            };
            service.run(&fresco, open_window)
        };
        if let Err(error) = run() {
            eprintln!("arca-ui: S/MIME sheet connection: {error:?}");
        }
        std::thread::sleep(Duration::from_secs(2));
    });
}

fn sheet_actions(
    width: f32,
    height: f32,
    scoped: bool,
    can_install: bool,
) -> [(Action, Rect, &'static str, bool); 4] {
    let x = 22.0;
    let r = |x, y, w| Rect { x, y, w, h: 43.0 };
    let row_w = (width - 2.0 * x).max(1.0);
    let footer_w = ((row_w - 12.0) / 2.0).min(220.0);
    [
        (
            Action::Pick(Input::Certificate),
            r(x, height * 0.35, row_w),
            Input::Certificate.title(),
            scoped,
        ),
        (
            Action::Pick(Input::Key),
            r(x, height * 0.51, row_w),
            Input::Key.title(),
            scoped,
        ),
        (
            Action::Install,
            r(x + footer_w + 12.0, height - 63.0, footer_w),
            "Add identity",
            can_install,
        ),
        (
            Action::Cancel,
            r(x, height - 63.0, footer_w),
            "Cancel",
            true,
        ),
    ]
}

struct SheetRender<'a> {
    persona: Option<&'a str>,
    scoped: bool,
    has_certificate: bool,
    has_key: bool,
    note: &'a str,
    font: Font,
    icon_font: Option<u32>,
    focus: usize,
    width: f32,
    height: f32,
    scale: f32,
    text_scale: f32,
    dark: bool,
}

fn render_sheet(win: &mut Connection, s: &SheetRender<'_>) -> io::Result<()> {
    let theme = if s.dark {
        Semantic::DARK
    } else {
        Semantic::LIGHT
    };
    let can_install = s.scoped && s.has_certificate && s.has_key;
    let actions = sheet_actions(s.width, s.height, s.scoped, can_install);
    let mut frame = win.frame()?;
    let mut px = Px {
        fr: &mut frame,
        k: s.scale,
    };
    let f = s.font;
    let body = (13.0 * s.text_scale).min(s.width / 38.0);
    let title = (20.0 * s.text_scale).min(s.width / 18.0);
    let title_y = s.height * 0.14;
    let mark_x = 22.0;
    let mark_y = (title_y - title * 0.36 - atrium_chrome::APP_MARK_SIZE * 0.5).max(8.0);

    px.rect(0.0, 0.0, s.width, s.height, theme.bg_elevated(), 0.0)?;
    atrium_chrome::draw_raw_app_mark(
        px.fr,
        s.icon_font,
        theme,
        mark_x,
        mark_y,
        s.scale,
        phosphor::CERTIFICATE,
    )?;
    px.text(
        f,
        title,
        mark_x + atrium_chrome::APP_MARK_SIZE + space::SM,
        title_y,
        theme.text_primary(),
        "Add S/MIME identity".into(),
    )?;
    let persona = s.persona.map_or_else(
        || "Personal".to_owned(),
        |name| {
            let mut chars = name.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        },
    );
    px.text(
        f,
        body,
        22.0,
        s.height * 0.23,
        theme.text_secondary(),
        format!("Arca will store this identity in {persona}."),
    )?;
    for (i, (action, r, label, enabled)) in actions.into_iter().enumerate() {
        let primary = matches!(action, Action::Install) && enabled;
        let focused = s.focus == i && enabled;
        let selected = match action {
            Action::Pick(Input::Certificate) => s.has_certificate,
            Action::Pick(Input::Key) => s.has_key,
            _ => false,
        };
        if primary {
            if focused {
                px.rect(r.x, r.y, r.w, r.h, theme.focus_ring(), 6.0)?;
                px.rect(
                    r.x + 2.0,
                    r.y + 2.0,
                    r.w - 4.0,
                    r.h - 4.0,
                    theme.accent_fill(),
                    4.0,
                )?;
            } else {
                px.rect(r.x, r.y, r.w, r.h, theme.accent_fill(), 6.0)?;
            }
        } else {
            let border = if focused {
                theme.focus_ring()
            } else if enabled {
                theme.border_strong()
            } else {
                theme.border_default()
            };
            let border_w = if focused { 2.0 } else { 1.0 };
            let fill = match action {
                Action::Cancel => theme.bg_elevated(),
                _ => theme.bg_surface(),
            };
            px.rect(r.x, r.y, r.w, r.h, border, 6.0)?;
            px.rect(
                r.x + border_w,
                r.y + border_w,
                r.w - 2.0 * border_w,
                r.h - 2.0 * border_w,
                fill,
                (6.0 - border_w).max(0.0),
            )?;
        }
        let color = if primary {
            theme.text_on_accent()
        } else if enabled {
            theme.text_primary()
        } else {
            theme.text_disabled()
        };
        let glyph = match action {
            Action::Pick(Input::Certificate) => Some((
                if selected {
                    phosphor::CHECK_CIRCLE
                } else {
                    phosphor::CERTIFICATE
                },
                if selected {
                    theme.success_fg()
                } else if enabled {
                    theme.text_secondary()
                } else {
                    theme.text_disabled()
                },
            )),
            Action::Pick(Input::Key) => Some((
                if selected {
                    phosphor::CHECK_CIRCLE
                } else {
                    phosphor::KEY
                },
                if selected {
                    theme.success_fg()
                } else if enabled {
                    theme.text_secondary()
                } else {
                    theme.text_disabled()
                },
            )),
            Action::Install => Some((phosphor::SEAL_CHECK, color)),
            Action::Cancel => None,
        };
        let mut text_x = r.x + space::SM;
        if let (Some(fid), Some((ch, glyph_color))) = (s.icon_font.filter(|&id| id != 0), glyph) {
            px.icon(
                fid,
                icon::SM,
                text_x,
                r.y + (r.h - icon::SM) * 0.5,
                glyph_color,
                ch,
            )?;
            text_x += icon::SM + space::XS;
        }
        let label = if selected {
            format!("{label}  ·  Selected")
        } else {
            label.into()
        };
        px.text(
            f,
            body,
            text_x,
            r.y + (r.h + body * 0.65) / 2.0,
            color,
            label,
        )?;
    }
    if !s.note.is_empty() {
        px.text(
            f,
            body,
            22.0,
            s.height * 0.74,
            theme.danger_fg(),
            s.note.into(),
        )?;
    }
    frame.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn capture_sheet(
        params: &SheetRender<'_>,
    ) -> (
        Vec<fresco_protocol::RectParams>,
        Vec<fresco_protocol::TextRunInstallPayload>,
    ) {
        let (client_sock, server_sock) = UnixStream::pair().expect("UnixStream::pair");
        let mut conn = Connection::wrap(client_sock).expect("wrap client");
        let mut server = aqueduct::Connection::wrap(server_sock).expect("wrap server");

        render_sheet(&mut conn, params).expect("render_sheet");
        drop(conn);

        let mut rects = Vec::new();
        let mut texts = Vec::new();
        while let Ok(msg) = server.recv_message() {
            match msg.op {
                fresco_protocol::control::OP_SCENE_NODE_SET => {
                    let set: fresco_protocol::SceneNodeSetPayload =
                        fresco_protocol::decode(&msg.payload).expect("decode SceneNodeSetPayload");
                    assert_eq!(set.op_id, fresco_protocol::scene_ops::ATRIUM_CORE_RECT);
                    let rp: fresco_protocol::RectParams =
                        fresco_protocol::decode(&set.params).expect("decode RectParams");
                    rects.push(rp);
                }
                fresco_protocol::control::OP_TEXT_RUN_INSTALL => {
                    let tr: fresco_protocol::TextRunInstallPayload =
                        fresco_protocol::decode(&msg.payload)
                            .expect("decode TextRunInstallPayload");
                    texts.push(tr);
                }
                fresco_protocol::control::OP_SCENE_FRAME_BEGIN
                | fresco_protocol::control::OP_SCENE_FRAME_END => {}
                other => panic!("unexpected wire op {other:#x}"),
            }
        }
        (rects, texts)
    }

    fn matches_color(rgba: [f32; 4], c: pergola::Color) -> bool {
        (rgba[0] - c.r).abs() < 1e-4
            && (rgba[1] - c.g).abs() < 1e-4
            && (rgba[2] - c.b).abs() < 1e-4
            && (rgba[3] - c.a).abs() < 1e-4
    }

    fn base_params(dark: bool) -> SheetRender<'static> {
        SheetRender {
            persona: Some("work"),
            scoped: true,
            has_certificate: true,
            has_key: true,
            note: "",
            font: Font {
                id: 1,
                ascent: 1.025,
            },
            icon_font: Some(7),
            focus: 2,
            width: WIDTH as f32,
            height: HEIGHT as f32,
            scale: 1.0,
            text_scale: 1.0,
            dark,
        }
    }

    #[test]
    fn smime_sheet_uses_elevated_bg_focus_ring_accent_fill_and_app_mark_in_light_and_dark() {
        let mut light_bg = None;
        let mut dark_bg = None;
        for dark in [false, true] {
            let theme = if dark { Semantic::DARK } else { Semantic::LIGHT };
            let params = base_params(dark);
            let (rects, texts) = capture_sheet(&params);

            // Root sheet fill uses bg_elevated(), never bg_window().
            let root = &rects[0];
            assert_eq!((root.x, root.y, root.w, root.h), (0.0, 0.0, 680.0, 520.0));
            assert!(matches_color([root.r, root.g, root.b, root.a], theme.bg_elevated()));
            assert!(!matches_color([root.r, root.g, root.b, root.a], theme.bg_window()));
            if dark {
                dark_bg = Some([root.r, root.g, root.b, root.a]);
            } else {
                light_bg = Some([root.r, root.g, root.b, root.a]);
            }

            // draw_raw_app_mark emits brand_border, brand_bg, brand_fg bar + 14 pt CERTIFICATE glyph.
            assert!(rects
                .iter()
                .any(|r| r.w == 22.0 && r.h == 22.0 && matches_color([r.r, r.g, r.b, r.a], theme.brand_border())));
            assert!(rects
                .iter()
                .any(|r| r.w == 20.0 && r.h == 20.0 && matches_color([r.r, r.g, r.b, r.a], theme.brand_bg())));
            assert!(rects
                .iter()
                .any(|r| r.w == 2.0 && r.h == 14.0 && matches_color([r.r, r.g, r.b, r.a], theme.brand_fg())));
            let mark_icon = texts
                .iter()
                .find(|t| t.font_id == 7 && t.text == phosphor::CERTIFICATE.to_string())
                .expect("AppMark CERTIFICATE glyph");
            assert_eq!(mark_icon.size_px, 14.0);
            assert!(matches_color([mark_icon.r, mark_icon.g, mark_icon.b, mark_icon.a], theme.brand_fg()));

            // Title sits cleanly to the right of the 22x22 AppMark.
            let title_run = texts
                .iter()
                .find(|t| t.text == "Add S/MIME identity")
                .expect("title run");
            assert!(title_run.x >= 22.0 + atrium_chrome::APP_MARK_SIZE + space::XS);

            // Focused primary CTA uses focus_ring() border and accent_fill() body (<= 1 accent_fill CTA),
            // and never misuses accent_fg() for a button fill or focus ring.
            let actions = sheet_actions(WIDTH as f32, HEIGHT as f32, true, true);
            let install_rect = actions[2].1;
            let accent_fill_rects: Vec<_> = rects
                .iter()
                .filter(|r| matches_color([r.r, r.g, r.b, r.a], theme.accent_fill()))
                .collect();
            assert_eq!(accent_fill_rects.len(), 1, "at most 1 accent_fill CTA per sheet");
            assert_eq!(
                (accent_fill_rects[0].x, accent_fill_rects[0].y, accent_fill_rects[0].w, accent_fill_rects[0].h),
                (install_rect.x + 2.0, install_rect.y + 2.0, install_rect.w - 4.0, install_rect.h - 4.0)
            );
            assert!(
                rects.iter().any(|r| r.x == install_rect.x
                    && r.y == install_rect.y
                    && r.w == install_rect.w
                    && r.h == install_rect.h
                    && matches_color([r.r, r.g, r.b, r.a], theme.focus_ring())),
                "focused action must use theme.focus_ring()"
            );
            if theme.accent_fg() != theme.focus_ring() {
                assert!(
                    !rects.iter().any(|r| matches_color([r.r, r.g, r.b, r.a], theme.accent_fg())),
                    "accent_fg must never be used as a rect fill or focus border"
                );
            }

            // Primary CTA label + SEAL_CHECK glyph use text_on_accent() inside install_rect.
            let cta_label = texts.iter().find(|t| t.text == "Add identity").expect("CTA label");
            assert!(matches_color([cta_label.r, cta_label.g, cta_label.b, cta_label.a], theme.text_on_accent()));
            assert!(install_rect.contains(cta_label.x, install_rect.y + 10.0));
            let cta_icon = texts
                .iter()
                .find(|t| t.font_id == 7 && t.text == phosphor::SEAL_CHECK.to_string())
                .expect("CTA SEAL_CHECK glyph");
            assert!(install_rect.contains(cta_icon.x, cta_icon.y));
            assert!(matches_color([cta_icon.r, cta_icon.g, cta_icon.b, cta_icon.a], theme.text_on_accent()));

            // Selected certificate & key rows show CHECK_CIRCLE glyphs in success_fg() inside their action rects.
            let checks: Vec<_> = texts
                .iter()
                .filter(|t| t.font_id == 7 && t.text == phosphor::CHECK_CIRCLE.to_string())
                .collect();
            assert_eq!(checks.len(), 2);
            assert!(actions[0].1.contains(checks[0].x, checks[0].y));
            assert!(actions[1].1.contains(checks[1].x, checks[1].y));
            for chk in checks {
                assert!(matches_color([chk.r, chk.g, chk.b, chk.a], theme.success_fg()));
            }
        }
        assert_ne!(light_bg, dark_bg, "Light and Dark themes must render distinct surfaces");
    }

    #[test]
    fn smime_sheet_before_selection_has_zero_accent_fill_and_handles_missing_icon_font() {
        let mut params = base_params(false);
        params.has_certificate = false;
        params.has_key = false;
        params.focus = 0;
        params.note = "Wait until the sheet is fully visible and try again.";

        let (rects, texts) = capture_sheet(&params);
        let theme = Semantic::LIGHT;
        assert_eq!(
            rects.iter().filter(|r| matches_color([r.r, r.g, r.b, r.a], theme.accent_fill())).count(),
            0,
            "disabled Install CTA must not render accent_fill"
        );
        // Unselected rows show CERTIFICATE (row 0) and KEY (row 1).
        let actions = sheet_actions(WIDTH as f32, HEIGHT as f32, true, false);
        assert!(texts.iter().any(|t| t.font_id == 7
            && t.text == phosphor::CERTIFICATE.to_string()
            && actions[0].1.contains(t.x, t.y)));
        assert!(texts.iter().any(|t| t.font_id == 7
            && t.text == phosphor::KEY.to_string()
            && actions[1].1.contains(t.x, t.y)));
        // Error note uses danger_fg().
        let note = texts
            .iter()
            .find(|t| t.text == params.note)
            .expect("note run");
        assert!(matches_color([note.r, note.g, note.b, note.a], theme.danger_fg()));

        // Missing icon font (None and Some(0)) renders cleanly with 0 icon runs and intact AppMark rects.
        for missing in [None, Some(0)] {
            params.icon_font = missing;
            let (rects, texts) = capture_sheet(&params);
            assert!(rects.iter().any(|r| r.w == 22.0 && r.h == 22.0));
            assert!(texts.iter().all(|t| t.font_id == 1));
        }
    }
}
