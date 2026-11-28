//! A normal app-owned graphics connection. The trusted broker binds the
//! worker's private output window to a slot in this parent.
use super::Result;
use fresco_client::{Connection, Event, JAILED_FRESCO_SOCKET};
use fresco_protocol::{RectParams, WindowHints};
use std::time::{Duration, Instant};

pub const WIDTH: u32 = 216;
pub const HEIGHT: u32 = 132;
// All positions here are logical Fresco points. The test captures a 1x display.
const BUTTON: [f32; 4] = [110., 53., 92., 32.];
const INK: [f32; 4] = [0.08, 0.12, 0.18, 1.];

pub struct Parent {
    display: Connection,
    id: u32,
    font: u32,
    pub token: [u8; 16],
    role_a: bool,
}

fn rect(bounds: [f32; 4], rgb: [f32; 3], scale: f32, radius: f32) -> RectParams {
    let [x, y, w, h] = bounds.map(|p| p * scale);
    RectParams {
        x,
        y,
        w,
        h,
        r: rgb[0],
        g: rgb[1],
        b: rgb[2],
        a: 1.,
        radius: radius * scale,
    }
}

impl Parent {
    pub fn open(role: &str) -> Result<Self> {
        Self::on_display(role, Connection::connect(JAILED_FRESCO_SOCKET)?)
    }

    fn on_display(role: &str, mut display: Connection) -> Result<Self> {
        display.set_read_timeout(Some(Duration::from_secs(15)))?;
        let role_a = role == "a";
        let hints = WindowHints {
            min_size: Some((WIDTH, HEIGHT)),
            server_decorations: Some(false),
            initial_position: Some((if role_a { 36 } else { 385 }, 142)),
            ..Default::default()
        };
        let id = display.window_create(
            WIDTH,
            HEIGHT,
            format!("Fresco 3D · {}", role.to_uppercase()),
            hints,
        )?;
        eprintln!(
            "FRESCO_PARENT_CREATED role={role} title=\"Fresco 3D · {}\" renderer_local_window={id}",
            role.to_uppercase()
        );
        let font = display
            .font_open("system-sans")
            .map_err(|e| format!("opening app font: {e}"))?
            .font_id;
        if font == 0 {
            return Err("system-sans unavailable in the parent window".into());
        }
        let until = Instant::now() + Duration::from_secs(15);
        let token = loop {
            let left = until
                .checked_duration_since(Instant::now())
                .ok_or("missing parent embed token")?;
            match display
                .wait_event(Some(left))
                .map_err(|e| format!("waiting for parent embed token: {e}"))?
            {
                Some(Event::EmbedToken { window_id, token }) if window_id == id => break token,
                Some(Event::CloseRequested { window_id }) if window_id == id => {
                    return Err("parent closed during setup".into())
                }
                None => return Err("timed out receiving parent embed token".into()),
                _ => (),
            }
        };
        let mut parent = Self {
            display,
            id,
            font,
            token,
            role_a,
        };
        parent
            .draw(false)
            .map_err(|e| format!("drawing parent chrome: {e}"))?;
        eprintln!(
            "FRESCO_PARENT_PRESENT role={role} view=1 app_display_bytes={} local_window={id}",
            parent.display.encoded_bytes()
        );
        Ok(parent)
    }

    fn draw(&mut self, moved: bool) -> Result<()> {
        let k = self.display.window_scale(self.id);
        let mut frame = self.display.frame()?;
        frame.rect(rect(
            [0., 0., WIDTH as f32, HEIGHT as f32],
            [0.92, 0.94, 0.95],
            k,
            0.,
        ))?;
        let title = if self.role_a {
            "Fresco 3D · A"
        } else {
            "Fresco 3D · B"
        };
        frame.text_run_weight(self.font, 17. * k, 16. * k, 10. * k, INK, title, 600)?;
        // The child covers the interior of this border at (16,40,80,60).
        frame.rect(rect([15., 39., 82., 62.], [0.20, 0.25, 0.28], k, 0.))?;
        let label = if self.role_a {
            "Red panel"
        } else {
            "Green panel"
        };
        frame.text_run(self.font, 12. * k, 16. * k, 106. * k, INK, label)?;
        if self.role_a {
            frame.rect(rect(BUTTON, [0.09, 0.20, 0.34], k, 5.))?;
            frame.text_run_weight(
                self.font,
                12. * k,
                118. * k,
                62. * k,
                [1.; 4],
                "Move camera",
                600,
            )?;
            frame.text_run(
                self.font,
                11. * k,
                110. * k,
                92. * k,
                INK,
                if moved { "View 2" } else { "View 1" },
            )?;
        } else {
            frame.text_run(self.font, 13. * k, 110. * k, 62. * k, INK, "Fixed camera")?;
        }
        frame.finish()?;
        self.display.window_present(self.id)?;
        Ok(())
    }

    pub fn camera_press(&mut self) -> Result<()> {
        let until = Instant::now() + Duration::from_secs(150);
        loop {
            let left = until
                .checked_duration_since(Instant::now())
                .ok_or("camera input timed out")?;
            match self
                .display
                .wait_event(Some(left))
                .map_err(|e| format!("waiting for parent pointer input: {e}"))?
            {
                Some(Event::PointerButton {
                    window_id,
                    x,
                    y,
                    button: 1,
                    pressed: true,
                    ..
                }) if window_id == self.id && in_button(x, y) => {
                    eprintln!(
                        "FRESCO_CAMERA_UI_PRESS parent={} x={x:.2} y={y:.2}",
                        self.id
                    );
                    return Ok(());
                }
                Some(Event::Resized { window_id, .. }) if window_id == self.id => {
                    self.draw(false)?
                }
                Some(Event::CloseRequested { window_id }) if window_id == self.id => {
                    return Err("camera window closed".into())
                }
                None => return Err("no camera button press before deadline".into()),
                _ => (),
            }
        }
    }

    pub fn moved(&mut self) -> Result<()> {
        let before = self.display.encoded_bytes();
        self.draw(true)?;
        eprintln!(
            "FRESCO_PARENT_PRESENT role=a view=2 app_display_delta_bytes={} local_window={}",
            self.display.encoded_bytes() - before,
            self.id
        );
        Ok(())
    }
}

fn in_button(x: f32, y: f32) -> bool {
    let [left, top, w, h] = BUTTON;
    (left..left + w).contains(&x) && (top..top + h).contains(&y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aqueduct::{flag, Connection as Wire, CLASS_DISPLAY};
    use fresco_protocol::{
        control, decode, encode, EmbedTokenEvent, FontOpenResponse, InputPointerButtonEvent,
        TextRunInstallPayload, WindowCloseRequestedEvent, WindowCreatePayload, WindowCreateReply,
    };
    use std::os::unix::net::UnixStream;

    #[test]
    fn socket_parent_presents_its_own_chrome_and_filters_input() -> Result<()> {
        for (press, role) in [(true, "a"), (false, "b")] {
            let (app, server) = UnixStream::pair()?;
            server.set_read_timeout(Some(Duration::from_secs(2)))?;
            let (release, hold) = std::sync::mpsc::channel();
            let send = std::thread::spawn(move || -> Result<()> {
                let mut c = Wire::wrap(server)?;
                let request = c.recv_message()?;
                assert_eq!(request.op, control::OP_WINDOW_CREATE);
                let request: WindowCreatePayload = decode(&request.payload)?;
                assert_eq!(
                    request.title,
                    format!("Fresco 3D · {}", role.to_uppercase())
                );
                assert_eq!(request.hints.min_size, Some((WIDTH, HEIGHT)));
                c.send_message(
                    CLASS_DISPLAY,
                    control::OP_WINDOW_CREATE,
                    flag::IS_RESPONSE,
                    &encode(&WindowCreateReply {
                        window_id: 7,
                        scale_milli: 1000,
                    })?,
                )?;
                c.send_message(
                    CLASS_DISPLAY,
                    control::EV_WINDOW_EMBED_TOKEN,
                    flag::ASYNC_EVENT,
                    &encode(&EmbedTokenEvent {
                        window_id: 7,
                        token: [11; 16],
                    })?,
                )?;
                assert_eq!(c.recv_message()?.op, control::OP_FONT_OPEN);
                c.send_message(
                    CLASS_DISPLAY,
                    control::OP_FONT_OPEN,
                    flag::IS_RESPONSE,
                    &encode(&FontOpenResponse {
                        font_id: 1,
                        units_per_em: 1000,
                        ascent_units: 800,
                        descent_units: -200,
                        mono_advance_units: 0,
                    })?,
                )?;
                let mut labels = Vec::new();
                for _ in 0..24 {
                    let msg = c.recv_message()?;
                    if msg.op == control::OP_WINDOW_PRESENT {
                        break;
                    }
                    if msg.op == control::OP_TEXT_RUN_INSTALL {
                        assert_eq!(msg.flags, 7);
                        labels.push(decode::<TextRunInstallPayload>(&msg.payload)?.text);
                    }
                }
                let label = if role == "a" {
                    "Move camera"
                } else {
                    "Fixed camera"
                };
                assert!(labels.iter().any(|s| s == label));
                // Each of these packets must fail the app's camera test.
                for (id, x, button, down) in [
                    (8, 156., 1, true),
                    (7, 56., 1, true),
                    (7, 156., 2, true),
                    (7, 156., 1, false),
                ] {
                    c.send_message(
                        CLASS_DISPLAY,
                        control::EV_INPUT_POINTER_BUTTON,
                        flag::ASYNC_EVENT,
                        &encode(&InputPointerButtonEvent {
                            window_id: id,
                            x,
                            y: 69.,
                            button,
                            pressed: down,
                            modifiers: 0,
                            activation: [0; 16],
                        })?,
                    )?;
                }
                if press {
                    c.send_message(
                        CLASS_DISPLAY,
                        control::EV_INPUT_POINTER_BUTTON,
                        flag::ASYNC_EVENT,
                        &encode(&InputPointerButtonEvent {
                            window_id: 7,
                            x: 156.,
                            y: 69.,
                            button: 1,
                            pressed: true,
                            modifiers: 0,
                            activation: [0; 16],
                        })?,
                    )?;
                } else {
                    c.send_message(
                        CLASS_DISPLAY,
                        control::EV_WINDOW_CLOSE_REQUESTED,
                        flag::ASYNC_EVENT,
                        &encode(&WindowCloseRequestedEvent { window_id: 7 })?,
                    )?;
                }
                hold.recv_timeout(Duration::from_secs(2))?;
                Ok(())
            });
            let mut parent = Parent::on_display(role, Connection::wrap(app)?)?;
            assert_eq!(parent.token, [11; 16]);
            let result = parent.camera_press();
            if press {
                result?;
            } else {
                assert_eq!(result.unwrap_err().to_string(), "camera window closed");
            }
            release.send(())?;
            send.join().map_err(|_| "display fixture panicked")??;
        }
        Ok(())
    }

    #[test]
    fn only_the_parent_button_controls_the_camera() {
        assert!(super::in_button(156., 69.));
        assert!(!super::in_button(56., 70.)); // embedded scene
        assert!(!super::in_button(202., 69.)); // adjoining chrome
        assert!(!super::in_button(156., 85.));
    }
}
