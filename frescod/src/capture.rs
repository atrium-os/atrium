//! Pictures of the screen for forum-wm (screenshot.md §3.1).
//!
//! A request waits here until the render loop has drawn the next frame;
//! [`serve`] answers it from that frame, right after it is composed. The
//! whole screen and an area are the frame itself with excluded surfaces
//! grey and protected video black. A window's own picture is composed
//! again from its own surfaces alone over an opaque fill, so nothing that
//! is under a transparent part of it, or over it, is in the picture.
//!
//! Only forum-wm asks (socket_server checks the `fresco-wm` grant and
//! Forum's uid before calling [`ask`]), and at most [`capture::PER_SECOND`]
//! a second, one at a time.

use std::collections::HashMap;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use fresco_scene_server::capture::{self, Gate, Picture, Refused, What};
use fresco_scene_server::window::Compositor;

use crate::render_backend::Backend;

/// How long a request waits for a frame.
const WAIT: Duration = Duration::from_secs(1);

struct Request {
    what: What,
    /// For a window: the uid that must own it.
    owner: Option<u32>,
    keep: Vec<u32>,
    reply: SyncSender<Result<Picture, Refused>>,
}

static GATE: Mutex<Gate> = Mutex::new(Gate::new());
static PENDING: Mutex<Option<Request>> = Mutex::new(None);
static SHOWN: Mutex<Shown> = Mutex::new(Shown { protected: Vec::new(), video_of: Vec::new() });

/// What the last frame showed that a picture needs beyond the layers.
struct Shown {
    /// Protected video: (its window, screen rect).
    protected: Vec<(u32, [i32; 4])>,
    /// Video layer -> the window it belongs to.
    video_of: Vec<(u32, u32)>,
}

/// The last frame's protected video and video layers, noted as it is put
/// together.
pub fn note_frame(protected: Vec<(u32, [i32; 4])>, video_of: Vec<(u32, u32)>) {
    *SHOWN.lock().unwrap_or_else(PoisonError::into_inner) = Shown { protected, video_of };
}

/// Whether a request waits for the next frame (which must then be
/// composed, not scanned out straight).
pub fn pending() -> bool {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner).is_some()
}

/// Take `what` from the next frame, with every client window `keep`
/// doesn't name greyed as excluded ones are. A window must be owned by
/// `owner`. `wake` asks the render loop for one.
pub fn ask(what: What, owner: Option<u32>, keep: Vec<u32>, wake: &dyn Fn()) -> Result<Picture, Refused> {
    GATE.lock().unwrap_or_else(PoisonError::into_inner).start(Instant::now())?;
    // Ends the picture however this returns, a panic included.
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            PENDING.lock().unwrap_or_else(PoisonError::into_inner).take();
            GATE.lock().unwrap_or_else(PoisonError::into_inner).done();
        }
    }
    let _done = Done;
    let (tx, rx) = sync_channel(1);
    *PENDING.lock().unwrap_or_else(PoisonError::into_inner) = Some(Request { what, owner, keep, reply: tx });
    wake();
    let answer = rx
        .recv_timeout(WAIT)
        .unwrap_or_else(|_| Err(Refused::Failed("the screen did not draw in time".into())));
    // `_done` takes back a request that timed out, so it isn't served to
    // no one later.
    answer
}

/// Answer the waiting request, if any, from the frame `renderer` just
/// composed (`width` x `height`).
pub fn serve(renderer: &Backend<'_>, comp: &Mutex<Compositor>, width: u32, height: u32) {
    let Some(req) = PENDING.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
    let _ = req.reply.try_send(take(renderer, comp, width, height, req.what, req.owner, &req.keep));
}

fn take(renderer: &Backend<'_>, comp: &Mutex<Compositor>, width: u32, height: u32, what: What, owner: Option<u32>, keep: &[u32]) -> Result<Picture, Refused> {
    let (layers, family) = {
        let c = comp.lock().unwrap_or_else(PoisonError::into_inner);
        let family = match what {
            What::Surface(id) => {
                let owned = u16::try_from(id).ok().and_then(|k| c.windows.get(&k)).is_some_and(|w| Some(w.owner_uid) == owner && w.owner_uid != 0);
                if !owned {
                    return Err(Refused::UnknownSurface);
                }
                Some(capture::family(&c, id))
            }
            _ => None,
        };
        let mut layers = capture::layers(&c);
        // A client window Forum didn't name (one that mapped since its
        // look, too) is grey; frescod's own surfaces aren't client windows.
        for l in layers.iter_mut() {
            let client = u16::try_from(l.id).ok().is_some_and(|k| c.windows.contains_key(&k));
            if client && !keep.contains(&capture::judged_as(&c, l.id)) {
                l.excluded = true;
            }
        }
        (layers, family)
    };
    let shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let failed = |e: Box<dyn std::error::Error>| Refused::Failed(e.to_string());
    match family {
        Some(family) => {
            let r = capture::region(what, width, height, &layers)?;
            let video_of: HashMap<u32, u32> = shown.video_of.iter().copied().collect();
            let keep = |id: u32| family.keep.contains(&id) || video_of.get(&id).is_some_and(|w| family.keep.contains(w));
            let px = renderer.alone(r, &keep).map_err(failed)?;
            capture::cover_alone(px, r, &layers, &family, &shown.protected)
        }
        None => {
            let r = capture::region(what, width, height, &layers)?;
            let px = renderer.read_region(r, width, height).map_err(failed)?;
            let protected: Vec<[i32; 4]> = shown.protected.iter().map(|(_, r)| *r).collect();
            capture::cover_screen(px, r, &layers, &protected)
        }
    }
}
