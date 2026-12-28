//! Guarded prompt receipts tied to the scene that reached scanout.
use std::sync::Mutex;

use fresco_scene_server::window::Compositor;
use crate::outputs;

/// The exact guarded drawing selected for this composition. Its window token
/// prevents a delayed flip from crediting a later window with the same id.
#[derive(Clone)]
pub(crate) struct GuardFrame {
    pub id: u16,
    pub token: [u8; 16],
    pub commit: u64,
    pub rect: [i32; 4],
    pub pixel_gen: Option<u64>,
}

impl GuardFrame {
    pub fn on(&self, v: outputs::Viewport) -> bool {
        let [x, y, right, bottom] = self.rect.map(i64::from);
        x >= i64::from(v.x) && y >= i64::from(v.y)
            && right <= i64::from(v.x) + i64::from(v.width)
            && bottom <= i64::from(v.y) + i64::from(v.height)
    }

    pub fn landed(&self, comp: &Mutex<Compositor>, now: u64) {
        let mut c = comp.lock().unwrap();
        if let Some(w) = c.windows.get_mut(&self.id) {
            if w.embed_token == self.token && w.guard.is_some() {
                w.presented.landed(self.commit, now);
            }
        }
    }
}

/// Only a confirmed fence for this submitted output frame can issue its receipts.
pub fn observe_scanout(
    pending: &mut Vec<(u64, GuardFrame)>, submitted: u64, timeline: std::io::Result<u64>,
    comp: &Mutex<Compositor>,
) {
    if !timeline.is_ok_and(|value| value >= submitted) { return; }
    let now = crate::activation::now_ns();
    for (frame, guard) in pending.drain(..) {
        if frame == submitted { guard.landed(comp, now); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{activation, credential, CasStore, EnvelopeFrontend};
    use fresco_protocol::activation::{kind, op, ConsumeFramePrompt, ConsumeResult, ConsumeWindow};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn display_info_cannot_release_a_held_consent_frame() {
        let _serial = credential::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let comp = Arc::new(Mutex::new(Compositor::new()));
        let rect = [0, 40, 400, 240];
        let (id, window) = {
            let mut c = comp.lock().unwrap();
            c.mint_embed_tokens = true;
            let id = c.create(1, (400, 200));
            assert!(c.set_guard(id, 1, Some([0, 0, 400, 200])));
            (id, c.windows[&id].embed_token)
        };
        let first = GuardFrame { id, token: window, commit: 1, rect, pixel_gen: None };
        let final_page = GuardFrame { commit: 2, ..first.clone() };
        let start = activation::now_ns();
        credential::observe_frame_with(&comp, &[(u32::from(id), rect)], [0, 0, 800, 600], start, &[]);
        first.landed(&comp, start);
        std::thread::sleep(Duration::from_nanos(fresco_protocol::credential::STILL_NS + 1));

        let mut frontend = EnvelopeFrontend::new(Arc::new(Mutex::new(CasStore::new())), comp.clone());
        frontend.set_display_mode(800, 600, 60_000);
        let message = aqueduct::Message { opcode_class: aqueduct::CLASS_DISPLAY,
            op: fresco_protocol::control::OP_DISPLAY_INFO, flags: 0, kind: aqueduct::MessageKind::Request, payload: vec![] };
        let replies = frontend.dispatch(&message, 1).unwrap();
        let mode: fresco_protocol::DisplayInfoResponse = fresco_protocol::decode(&replies[0].payload).unwrap();
        assert_eq!((mode.width, mode.height), (800, 600));

        let (client, server) = UnixStream::pair().unwrap();
        let registry = comp.clone();
        let worker = std::thread::spawn(move || {
            let _ = activation::conn_loop(server, 1001, None, activation::Grants::Nobody, &|_| true, None, &[], &registry);
        });
        let mut conn = aqueduct::Connection::wrap(client).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mint = || activation::table().lock().unwrap().mint(activation::Entry {
            window_id: u32::from(id), uid: 1001, kind: kind::BUTTON, hid: 0, mods: 0,
            minted_ns: activation::now_ns(), counter: 0, drag_id: 0, purpose: 0, parent_window: 0, parent_uid: 0,
        });
        let mut spend = |press| {
            let req = ConsumeFramePrompt { prompt: ConsumeWindow { window, press, presenter_uid: 1001 }, commit: 2 };
            conn.send_message(aqueduct::CLASS_DISPLAY, op::CONSUME_FRAME_PROMPT, aqueduct::flag::RESPONSE_EXPECTED,
                              &fresco_protocol::encode(&req).unwrap()).unwrap();
            let result: ConsumeResult = fresco_protocol::decode(&conn.recv_message().unwrap().payload).unwrap();
            matches!(result, ConsumeResult::Ok { .. })
        };
        let early = mint();
        assert!(!spend(early), "display mode is available while the final drawing is held");
        let mut pending = vec![(17, final_page)];
        observe_scanout(&mut pending, 17, Err(std::io::Error::other("fence unavailable")), &comp);
        assert!(!spend(mint()), "failed fence query");
        observe_scanout(&mut pending, 17, Ok(16), &comp);
        assert!(!spend(mint()), "previous flip is still on screen");
        observe_scanout(&mut pending, 17, Ok(17), &comp);
        assert!(!spend(early), "delayed input minted on Continue cannot approve Install");
        assert!(spend(mint()), "a fresh press on the presented page counts");
        drop(conn);
        worker.join().unwrap();
    }
}
