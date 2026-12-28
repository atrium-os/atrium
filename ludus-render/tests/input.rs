//! What the player does in the worker's own window reaches the scene's
//! owner when it asks, and never otherwise; and the owner can ask what lies
//! at a point. A stand-in compositor plays the player. Needs
//! `sh shaders/build.sh`.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

use aqueduct::{envelope, flag, Header};
use fresco_3d::{
    input_batch, GeometryParams, Hit, Input, MaterialParams, ModelParams, PhysicalCameraParams,
    PhysicalEnvironmentParams, ACCEPT, CAMERA, DATA, ENVIRONMENT, FRAME, GEOMETRY, HELLO, INPUT, MATERIAL,
    MAX_INPUT_BATCH, MAX_RECORD, MODEL, PICK, QUIT, STREAM_POSITIONS, STREAM_TRIANGLES,
};
use fresco_protocol::{control, SceneNodeSetPayload, CLASS_DISPLAY};
use ludus_render::display::Display;
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, serve_shown, Config, SETTLE, STATS};
use ludus_render::Renderer;

const W: u32 = 64;
const H: u32 = 36;
const WINDOW: u32 = 23;

/// A compositor with one window: it answers what a display asks, and sends
/// what it is told to, saying when it has.
struct Compositor {
    say: mpsc::Sender<Vec<(u16, Vec<u8>)>>,
    said: mpsc::Receiver<()>,
    played: std::thread::JoinHandle<()>,
}

impl Compositor {
    fn new() -> (Self, UnixStream) {
        use fresco_protocol::{control::*, encode, DisplayInfoResponse, EmbedTokenEvent, ErrorReply, WindowCreateReply};
        let (client, server) = UnixStream::pair().unwrap();
        let (say, told) = mpsc::channel::<Vec<(u16, Vec<u8>)>>();
        let (tell, said) = mpsc::channel();
        let played = std::thread::spawn(move || {
            server.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            loop {
                match told.try_recv() {
                    Ok(events) => {
                        for (op, payload) in events {
                            c.send_message(CLASS_DISPLAY, op, flag::ASYNC_EVENT, &payload).unwrap();
                        }
                        tell.send(()).unwrap();
                    }
                    // The test hung up: the window goes with this thread.
                    Err(mpsc::TryRecvError::Disconnected) => return,
                    Err(mpsc::TryRecvError::Empty) => (),
                }
                let m = match c.recv_message() {
                    Ok(m) => m,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                    Err(_) => return,
                };
                let mut answer = |flags: u16, payload: Vec<u8>| {
                    c.send_message(CLASS_DISPLAY, m.op, flag::IS_RESPONSE | flags, &payload).unwrap()
                };
                match m.op {
                    OP_WINDOW_CREATE => {
                        answer(0, encode(&WindowCreateReply { window_id: WINDOW, scale_milli: 1000 }).unwrap());
                        let token = encode(&EmbedTokenEvent { window_id: WINDOW, token: [9; 16] }).unwrap();
                        c.send_message(CLASS_DISPLAY, EV_WINDOW_EMBED_TOKEN, flag::ASYNC_EVENT, &token).unwrap();
                    }
                    OP_SLOT_SET_SHM => {
                        answer(flag::IS_ERROR, encode(&ErrorReply { code: 0, message: "no".into() }).unwrap());
                        drop(c.take_fds(1).unwrap());
                    }
                    OP_DISPLAY_INFO => {
                        let info =
                            DisplayInfoResponse { width: 800, height: 600, reserved_top: 24, refresh_mhz: 60000, scale_milli: 1000 };
                        answer(0, encode(&info).unwrap());
                    }
                    _ => (),
                }
            }
        });
        (Self { say, said, played }, client)
    }

    /// Send these, and return once they are on the worker's socket.
    fn play(&self, events: Vec<(u16, Vec<u8>)>) {
        self.say.send(events).unwrap();
        self.said.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    fn close(self) {
        drop(self.say);
        self.played.join().unwrap();
    }
}

fn motion(window_id: u32, x: f32, y: f32) -> (u16, Vec<u8>) {
    let event = fresco_protocol::InputPointerMotionEvent { window_id, x, y };
    (control::EV_INPUT_POINTER_MOTION, fresco_protocol::encode(&event).unwrap())
}

fn press(x: f32, y: f32, pressed: bool) -> (u16, Vec<u8>) {
    let event = fresco_protocol::InputPointerButtonEvent {
        window_id: WINDOW, x, y, button: 1, pressed, modifiers: 2, activation: [0xa5; 16],
    };
    (control::EV_INPUT_POINTER_BUTTON, fresco_protocol::encode(&event).unwrap())
}

fn key(hid_usage: u16) -> (u16, Vec<u8>) {
    let event = fresco_protocol::InputKeyEvent {
        window_id: WINDOW, hid_usage, pressed: true, modifiers: 0, activation: [0xa5; 16], repeat: false,
    };
    (control::EV_INPUT_KEY, fresco_protocol::encode(&event).unwrap())
}

fn key_told(usage: u16) -> Input {
    Input::Key { usage, pressed: true, repeat: false, modifiers: 0 }
}

/// The owner's end of a worker's channel.
struct Owner {
    app: UnixStream,
    handle: Vec<u8>,
    version: u64,
}

impl Owner {
    fn send(&mut self, op: u16, flags: u16, payload: &[u8]) {
        let h = Header::new(CLASS_DISPLAY, op, flags, payload.len() as u32);
        envelope::write_message(&mut self.app, h, payload).unwrap();
        self.app.flush().unwrap();
    }
    fn next(&mut self) -> (u16, u16, Vec<u8>) {
        let mut buf = [0u8; MAX_RECORD];
        loop {
            let (h, p) = envelope::read_message(&mut self.app, &mut buf).unwrap();
            if h.op != FRAME {
                return (h.op, h.flags, p.to_vec());
            }
        }
    }
    /// Ask, and have the answer be the next thing but frames that comes: a
    /// batch of input nobody let come fails here.
    fn ask(&mut self, op: u16, payload: &[u8]) -> Result<Vec<u8>, String> {
        self.send(op, flag::RESPONSE_EXPECTED, payload);
        let (got, flags, payload) = self.next();
        assert_eq!(got, op, "something came that was not asked for");
        if flags == flag::IS_RESPONSE { Ok(payload) } else { Err(String::from_utf8(payload).unwrap()) }
    }
    /// The next batch, which must have been let come.
    fn batch(&mut self) -> Vec<Input> {
        let (op, flags, payload) = self.next();
        assert_eq!((op, flags), (INPUT, 0));
        input_batch(&payload).unwrap()
    }
    /// Batches until `count` events have come, letting each next one come
    /// but the last.
    fn events(&mut self, count: usize) -> Vec<Input> {
        let mut events = self.batch();
        while events.len() < count {
            self.send(INPUT, 0, &[]);
            events.extend(self.batch());
        }
        events
    }
    fn set<T: serde::Serialize>(&mut self, node_id: u32, op_id: u32, value: T) {
        let params = fresco_protocol::encode(&value).unwrap();
        let payload = fresco_protocol::encode(&SceneNodeSetPayload { node_id, op_id, params }).unwrap();
        self.send(control::OP_SCENE_NODE_SET, 0, &payload);
    }
    fn commit(&mut self) -> Result<Vec<u8>, String> {
        let payload = [self.handle.as_slice(), &self.version.to_le_bytes()].concat();
        let done = self.ask(ACCEPT, &payload);
        self.version += u64::from(done.is_ok());
        done
    }
    /// A square that fills the middle of the picture, one metre before it.
    fn scene(&mut self) {
        let positions: [f32; 12] = [-0.5, -0.5, 0., 0.5, -0.5, 0., 0.5, 0.5, 0., -0.5, 0.5, 0.];
        let stream = |which: u8, bytes: Vec<u8>| [&1u32.to_le_bytes()[..], &[which], &bytes].concat();
        self.set(1, GEOMETRY, GeometryParams { vertices: 4, triangles: 2, streams: 0 });
        self.send(DATA, 0, &stream(STREAM_POSITIONS, positions.iter().flat_map(|v| v.to_le_bytes()).collect()));
        self.send(DATA, 0, &stream(STREAM_TRIANGLES, [0u32, 1, 2, 0, 2, 3].iter().flat_map(|v| v.to_le_bytes()).collect()));
        self.set(2, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 });
        self.set(3, CAMERA, PhysicalCameraParams {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
        });
        self.set(4, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [1.; 3] });
        self.place(0.0);
        self.commit().unwrap();
    }
    fn place(&mut self, x: f32) {
        let world_from_mesh = [[1., 0., 0., x], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        self.set(5, MODEL, ModelParams { geometry: 1, material: 2, world_from_mesh });
    }
}

/// A worker, with a window on `compositor` or with none, and its owner.
fn worker(compositor: Option<UnixStream>) -> (Owner, std::thread::JoinHandle<std::io::Result<()>>) {
    let (app, theirs) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let served = std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/shaders")))
            .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
        let device = Vulkan::new(W, H).expect("a Vulkan adapter");
        let mut renderer = Renderer::new(device, &files.shaders(), 256).unwrap();
        let config = Config { token: [7; 16], generation: 1, grant: 1 << 20, assets: None };
        match compositor {
            Some(stream) => {
                let (mut display, _) = Display::open(stream, W, H, 1)?;
                serve_shown(theirs, config, &mut renderer, &mut display)
            }
            None => serve(theirs, config, &mut renderer, |_, _| Ok(())),
        }
    });
    let mut owner = Owner { app, handle: Vec::new(), version: 0 };
    owner.handle = owner.ask(HELLO, &[]).unwrap();
    (owner, served)
}

fn sized(width: f32, height: f32, buffer_width: u32, buffer_height: u32) -> (u16, Vec<u8>) {
    let event = fresco_protocol::WindowResizedEvent {
        window_id: WINDOW, width, height, scale_milli: 2000, buffer_width, buffer_height,
    };
    (control::EV_WINDOW_RESIZED, fresco_protocol::encode(&event).unwrap())
}

#[test]
fn an_owner_that_asks_is_told_what_the_player_does_in_the_frames_pixels_a_batch_at_a_time() {
    let (compositor, stream) = Compositor::new();
    let (mut owner, served) = worker(Some(stream));
    owner.scene();
    owner.ask(SETTLE, &[]).unwrap();

    // Nobody asked: nothing comes (`ask` would find it), now or later.
    compositor.play(vec![motion(WINDOW, 1.0, 1.0), press(1.0, 1.0, true), key(4)]);
    owner.ask(STATS, &[]).unwrap();
    let size = owner.ask(INPUT, &[]).unwrap();
    assert_eq!(size, [W.to_le_bytes(), H.to_le_bytes()].concat());
    owner.ask(STATS, &[]).unwrap();

    // The window is now twice the frame's size in points and four times in
    // pixels; a place in it is told in the frame's pixels. The pointer over
    // another window is not told.
    let focus = fresco_protocol::WindowFocusChangedEvent { window_id: WINDOW, gained: true, cause: 1 };
    let scroll = fresco_protocol::InputPointerScrollEvent { window_id: WINDOW, dx: 0.5, dy: -3.0, phase: 0 };
    compositor.play(vec![
        sized(128.0, 72.0, 256, 144),
        press(64.0, 9.0, true),
        (control::EV_WINDOW_FOCUS_CHANGED, fresco_protocol::encode(&focus).unwrap()),
        motion(WINDOW + 1, 7.0, 7.0),
        key(0x2c),
        press(-10.0, 80.0, false),
        (control::EV_INPUT_POINTER_SCROLL, fresco_protocol::encode(&scroll).unwrap()),
    ]);
    let told = [
        Input::Button { x: 32.0, y: 4.5, button: 1, pressed: true, modifiers: 2 },
        Input::Focus { gained: true },
        key_told(0x2c),
        Input::Button { x: -5.0, y: 40.0, button: 1, pressed: false, modifiers: 2 },
        Input::Scroll { dx: 0.5, dy: -3.0, phase: 0 },
    ];
    assert_eq!(owner.events(told.len()), told);

    // The batch taken last let no other come, however much is played; the
    // owner's other questions are answered meanwhile.
    compositor.play((0..100).map(|i| motion(WINDOW, i as f32, 0.0)).chain([key(5), key(6)]).collect());
    owner.ask(STATS, &[]).unwrap();
    owner.ask(STATS, &[]).unwrap();
    owner.send(INPUT, 0, &[]);
    // A hundred moves nobody was told of are one.
    assert_eq!(owner.events(3), [Input::Pointer { x: 49.5, y: 0.0 }, key_told(5), key_told(6)]);

    // More than the worker keeps: the owner learns that some is lost before
    // it learns the rest, which comes in batches of no more than the most.
    compositor.play((0..300).map(key).collect());
    for _ in 0..4 {
        owner.ask(STATS, &[]).unwrap();
    }
    owner.send(INPUT, 0, &[]);
    let events = owner.events(45);
    assert_eq!(events[0], Input::Lost);
    assert_eq!(events[1..], (256..300).map(key_told).collect::<Vec<_>>());
    compositor.play((0..200).map(key).collect());
    for _ in 0..4 {
        owner.ask(STATS, &[]).unwrap();
    }
    owner.send(INPUT, 0, &[]);
    assert_eq!(owner.batch().len(), MAX_INPUT_BATCH);

    // While the window is hidden, as it is when the seat is locked, nothing
    // done there is told; the owner learns that it holds nothing.
    loop {
        owner.send(INPUT, 0, &[]);
        if owner.batch().last() == Some(&key_told(199)) {
            break;
        }
    }
    let seen = |visible| {
        let event = fresco_protocol::WindowVisibilityChangedEvent { window_id: WINDOW, visible };
        (control::EV_WINDOW_VISIBILITY_CHANGED, fresco_protocol::encode(&event).unwrap())
    };
    compositor.play(vec![seen(false), key(7), press(1.0, 1.0, true), motion(WINDOW, 1.0, 1.0), seen(true), key(8)]);
    owner.send(INPUT, 0, &[]);
    assert_eq!(owner.events(2), [Input::Lost, key_told(8)]);

    // The scene was no part of all this.
    owner.place(0.25);
    owner.commit().unwrap();
    owner.ask(QUIT, &[]).unwrap();
    served.join().unwrap().unwrap();
    compositor.close();
}

#[test]
fn a_window_that_goes_ends_the_worker_at_its_next_frame_and_not_before() {
    for frame_after in [false, true] {
        let (compositor, stream) = Compositor::new();
        let (mut owner, served) = worker(Some(stream));
        owner.scene();
        owner.ask(SETTLE, &[]).unwrap();
        owner.ask(INPUT, &[]).unwrap();
        compositor.close();
        // An owner with nothing to show is served on, and may leave.
        owner.ask(STATS, &[]).unwrap();
        owner.ask(STATS, &[]).unwrap();
        // A question about the picture hears that there is none any more.
        assert_eq!(owner.ask(PICK, &[0; 8]), Err("unavailable".into()));
        if frame_after {
            owner.place(0.25);
            owner.commit().unwrap();
            assert!(served.join().unwrap().is_err(), "a frame was shown in no window");
        } else {
            owner.ask(QUIT, &[]).unwrap();
            served.join().unwrap().unwrap();
        }
    }
}

#[test]
fn an_owner_asks_what_lies_at_a_point_and_a_question_refused_leaves_the_scene_as_it_is() {
    let (mut owner, served) = worker(None);
    let at = |x: f32, y: f32| [x.to_le_bytes(), y.to_le_bytes()].concat();
    // There is no scene yet, and no window for input to come to.
    assert_eq!(owner.ask(PICK, &at(1.0, 1.0)), Err("invalid".into()));
    assert_eq!(owner.ask(INPUT, &[]), Err("unsupported".into()));
    owner.scene();
    // The square is the middle half of the picture each way.
    let hit = |owner: &mut Owner, x: f32, y: f32| Hit::from_wire(&owner.ask(PICK, &at(x, y)).unwrap()).unwrap();
    let middle = hit(&mut owner, 32.0, 18.0);
    assert_eq!(middle, (1, Some(Hit { node: 5, row: None, distance: 1.0 })));
    assert_eq!(hit(&mut owner, 15.5, 18.0), (1, None));
    assert_eq!(hit(&mut owner, 16.5, 18.0).1.map(|hit| hit.node), Some(5));
    // The answer is of the scene accepted last, drawn or not.
    owner.place(1.0);
    assert_eq!(hit(&mut owner, 32.0, 18.0), middle);
    owner.commit().unwrap();
    assert_eq!(hit(&mut owner, 32.0, 18.0), (2, None));

    // A point outside the picture, one that is no number and half a point,
    // each with an edit staged that is then taken.
    owner.place(0.0);
    for bad in [at(65.0, 1.0), at(1.0, f32::NAN), at(1.0, 1.0)[..7].to_vec(), Vec::new()] {
        assert_eq!(owner.ask(PICK, &bad), Err("invalid".into()));
    }
    owner.commit().unwrap();
    assert_eq!(hit(&mut owner, 32.0, 18.0), (3, middle.1));
    // To let a batch come that was never asked about is a mistake, which
    // the owner hears of at its next commit.
    owner.send(INPUT, 0, &[]);
    assert_eq!(owner.commit(), Err("invalid".into()));
    owner.ask(QUIT, &[]).unwrap();
    served.join().unwrap().unwrap();
}
