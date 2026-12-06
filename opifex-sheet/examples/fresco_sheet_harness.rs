//! Self-contained Fresco display + activation wire harness for live FreeBSD
//! `opifex-sheetd` E2E verification (`scripts/vm-fabrica-sheet-check.sh`).
//!
//! Speaks the real `fresco-protocol` (`CLASS_DISPLAY`) and
//! `fresco-protocol::activation` (`op::CONSUME` / `purpose::PROMPT`) wire
//! protocols over Unix domain sockets so the real production `opifex-sheetd`
//! binary (running as `_opifexsheet`, uid 65042) can be driven end-to-end
//! without modifying `opifex-sheet/src/` or adding crate dependencies.
//!
//! Sockets (passed via env vars or `--fresco` / `--activation` / `--control`):
//! - `FRESCO_SOCKET` (`0666`): serves `OP_APPEARANCE`, `OP_WINDOW_CREATE`,
//!   `OP_FONT_OPEN`, `OP_WINDOW_GUARD`, `OP_SCENE_TRACK_PRESENTATION`,
//!   `OP_SCENE_FRAME_BEGIN`, `OP_SCENE_NODE_SET`, `OP_SCENE_NODE_CLEAR`,
//!   `OP_TEXT_RUN_INSTALL`, `OP_SCENE_FRAME_END`, `OP_WINDOW_DESTROY`.
//! - `ACTIVATION_SOCKET` (`0666`): serves `activation::op::CONSUME` (and
//!   `CONSUME_FRAME_PROMPT`), verifying kernel peer UID and `presenter_uid`
//!   against `HARNESS_SHEET_UID` (default `65042`), `purpose == PROMPT`, and
//!   strict single-use consumption of tokens minted inside the active guard.
//! - `CONTROL_SOCKET` (`0600`, same UID as harness): accepts bounded text lines:
//!   - `PING` -> `OK pong`
//!   - `STATE` -> `OK window=<id> guard=<x,y,w,h|none>`
//!   - `CLICK <x> <y> 0` -> injects uncounted `EV_INPUT_POINTER_BUTTON` (`activation = NONE`)
//!   - `CLICK <x> <y> 1` -> verifies `(x, y)` lies within active `window_guard`,
//!     mints a fresh non-zero 16-byte CSPRNG token, and injects counted `EV_INPUT_POINTER_BUTTON`.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aqueduct::classes::CLASS_DISPLAY;
use aqueduct::envelope::{self, flag, Header};
use fresco_protocol::activation::{
    self, Consume, ConsumeFramePrompt, ConsumeResult, Token,
};
use fresco_protocol::{
    control, decode, encode, scene_ops, AppearancePayload, ErrorReply, FontOpenPayload,
    FontOpenResponse, InputPointerButtonEvent, SceneNodeSetPayload, TextRunInstallPayload,
    WindowCreatePayload, WindowCreateReply, WindowDestroyPayload, WindowGuardPayload,
    APPEARANCE_LIGHT,
};

const DEFAULT_SHEET_UID: u32 = 65042;
const MAX_FRESCO_PAYLOAD: usize = 256 * 1024;
const MAX_ACTIVATION_PAYLOAD: usize = 4 * 1024;
const MAX_CONTROL_LINE: usize = 256;
const MAX_ACTIVE_WINDOWS: usize = 64;
const MAX_PENDING_TOKENS: usize = 256;
const MAX_FRAME_TEXT_RUNS: usize = 512;
const MAX_LOG_TEXT_CHARS: usize = 160;

#[cfg(not(target_os = "linux"))]
fn peer_uid(s: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0u32, 0u32);
    // SAFETY: `s.as_raw_fd()` is an open connected Unix stream owned by the caller,
    // and `uid`/`gid` are valid stack locals.
    (unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(s: &UnixStream) -> Option<u32> {
    // SAFETY: `libc::ucred` is a plain C struct safe to zero-initialize.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `s.as_raw_fd()` is a live Unix socket and `cred` has `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(cred.uid)
}

fn current_euid() -> u32 {
    // SAFETY: `geteuid(2)` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

fn sanitize_for_log(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars().take(MAX_LOG_TEXT_CHARS) {
        if ch == '\r' || ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn log_line(msg: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{msg}");
    let _ = out.flush();
}

fn send_envelope(
    wr: &Arc<Mutex<UnixStream>>,
    op: u16,
    flags: u16,
    payload: &[u8],
) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload length overflow"))?;
    let hdr = Header::new(CLASS_DISPLAY, op, flags, len);
    let mut guard = wr.lock().unwrap_or_else(|e| e.into_inner());
    envelope::write_message(&mut *guard, hdr, payload)?;
    guard.flush()
}

fn mint_token() -> io::Result<Token> {
    let mut f = File::open("/dev/urandom")?;
    for _ in 0..8 {
        let mut tok = [0u8; 16];
        f.read_exact(&mut tok)?;
        if tok != activation::NONE {
            return Ok(tok);
        }
    }
    Err(io::Error::other("failed to mint non-zero activation token"))
}

struct WindowEntry {
    owner_uid: u32,
    guard: Option<[i32; 4]>,
    writer: Arc<Mutex<UnixStream>>,
}

struct MintedToken {
    window_id: u32,
    owner_uid: u32,
    minted_ns: u64,
}

struct SharedState {
    started: Instant,
    sheet_uid: u32,
    control_uid: u32,
    next_window_id: u32,
    next_font_id: u32,
    latest_window: Option<u32>,
    windows: HashMap<u32, WindowEntry>,
    tokens: HashMap<Token, MintedToken>,
}

impl SharedState {
    fn new(sheet_uid: u32, control_uid: u32) -> Self {
        Self {
            started: Instant::now(),
            sheet_uid,
            control_uid,
            next_window_id: 1,
            next_font_id: 1,
            latest_window: None,
            windows: HashMap::new(),
            tokens: HashMap::new(),
        }
    }

    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn drop_window_tokens(&mut self, window_id: u32) {
        self.tokens.retain(|_, tok| tok.window_id != window_id);
    }

    fn refresh_latest_window(&mut self) {
        self.latest_window = self.windows.keys().copied().max();
    }
}

struct FrameAccum {
    in_frame: bool,
    window_id: u32,
    rect_count: usize,
    texts: Vec<String>,
}

impl FrameAccum {
    fn new() -> Self {
        Self {
            in_frame: false,
            window_id: 0,
            rect_count: 0,
            texts: Vec::new(),
        }
    }

    fn reset(&mut self, window_id: u32) {
        self.in_frame = true;
        self.window_id = window_id;
        self.rect_count = 0;
        self.texts.clear();
    }
}

fn handle_fresco_client(stream: UnixStream, state: Arc<Mutex<SharedState>>) {
    let Some(uid) = peer_uid(&stream) else {
        log_line("HARNESS fresco_reject reason=no_peer_uid");
        return;
    };
    let Ok(wr_stream) = stream.try_clone() else {
        return;
    };
    let mut rd = stream;
    let wr = Arc::new(Mutex::new(wr_stream));
    let mut buf = vec![0u8; MAX_FRESCO_PAYLOAD];
    let mut owned_windows: Vec<u32> = Vec::new();
    let mut frame = FrameAccum::new();

    log_line(&format!("HARNESS fresco_connect uid={uid}"));

    loop {
        let (hdr, payload) = match envelope::read_message(&mut rd, &mut buf) {
            Ok(msg) => msg,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                log_line(&format!("HARNESS fresco_read_err uid={uid} err={e}"));
                break;
            }
        };

        if hdr.opcode_class != CLASS_DISPLAY {
            log_line(&format!(
                "HARNESS fresco_unknown_class uid={uid} class={} op={:#x}",
                hdr.opcode_class, hdr.op
            ));
            continue;
        }

        match hdr.op {
            control::OP_APPEARANCE => {
                let reply = AppearancePayload {
                    scheme: APPEARANCE_LIGHT,
                    high_contrast: false,
                    accent: 0,
                    text_size_milli: 1000,
                };
                match encode(&reply) {
                    Ok(bytes) => {
                        if send_envelope(&wr, control::OP_APPEARANCE, flag::IS_RESPONSE, &bytes)
                            .is_err()
                        {
                            break;
                        }
                        log_line(&format!(
                            "HARNESS appearance uid={uid} scheme=light text_scale=1.0"
                        ));
                    }
                    Err(_) => break,
                }
            }
            control::OP_WINDOW_CREATE => {
                let Ok(req) = decode::<WindowCreatePayload>(payload) else {
                    log_line(&format!("HARNESS bad_payload uid={uid} op=WINDOW_CREATE"));
                    break;
                };
                let win_id = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.windows.len() >= MAX_ACTIVE_WINDOWS {
                        log_line(&format!("HARNESS window_limit_reached uid={uid}"));
                        break;
                    }
                    let id = st.next_window_id;
                    st.next_window_id = st.next_window_id.saturating_add(1).max(1);
                    st.windows.insert(
                        id,
                        WindowEntry {
                            owner_uid: uid,
                            guard: None,
                            writer: Arc::clone(&wr),
                        },
                    );
                    st.latest_window = Some(id);
                    id
                };
                owned_windows.push(win_id);
                let reply = WindowCreateReply {
                    window_id: win_id,
                    scale_milli: 1000,
                };
                match encode(&reply) {
                    Ok(bytes) => {
                        if send_envelope(&wr, control::OP_WINDOW_CREATE, flag::IS_RESPONSE, &bytes)
                            .is_err()
                        {
                            break;
                        }
                        log_line(&format!(
                            "HARNESS window_create id={win_id} uid={uid} size={}x{} title={}",
                            req.width,
                            req.height,
                            sanitize_for_log(&req.title)
                        ));
                    }
                    Err(_) => break,
                }
            }
            control::OP_FONT_OPEN => {
                let Ok(req) = decode::<FontOpenPayload>(payload) else {
                    log_line(&format!("HARNESS bad_payload uid={uid} op=FONT_OPEN"));
                    break;
                };
                let font_id = {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    let id = st.next_font_id;
                    st.next_font_id = st.next_font_id.saturating_add(1).max(1);
                    id
                };
                let reply = FontOpenResponse {
                    font_id,
                    units_per_em: 1000,
                    ascent_units: 800,
                    descent_units: -200,
                    mono_advance_units: 0,
                };
                match encode(&reply) {
                    Ok(bytes) => {
                        if send_envelope(&wr, control::OP_FONT_OPEN, flag::IS_RESPONSE, &bytes)
                            .is_err()
                        {
                            break;
                        }
                        log_line(&format!(
                            "HARNESS font_open id={font_id} uid={uid} name={}",
                            sanitize_for_log(&req.name)
                        ));
                    }
                    Err(_) => break,
                }
            }
            control::OP_WINDOW_GUARD => {
                let Ok(req) = decode::<WindowGuardPayload>(payload) else {
                    log_line(&format!("HARNESS bad_payload uid={uid} op=WINDOW_GUARD"));
                    break;
                };
                if !owned_windows.contains(&req.window_id) {
                    log_line(&format!(
                        "HARNESS window_guard_denied uid={uid} id={}",
                        req.window_id
                    ));
                    continue;
                }
                {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    let changed = st
                        .windows
                        .get_mut(&req.window_id)
                        .map(|win| {
                            let diff = win.guard != req.rect;
                            win.guard = req.rect;
                            diff
                        })
                        .unwrap_or(false);
                    if changed || req.rect.is_none() {
                        st.drop_window_tokens(req.window_id);
                    }
                }
                match req.rect {
                    Some([x, y, w, h]) => log_line(&format!(
                        "HARNESS window_guard id={} rect={x},{y},{w},{h}",
                        req.window_id
                    )),
                    None => log_line(&format!("HARNESS window_guard id={} rect=none", req.window_id)),
                }
            }
            control::OP_SCENE_TRACK_PRESENTATION => {
                log_line(&format!(
                    "HARNESS track_presentation uid={uid} window={}",
                    hdr.flags
                ));
            }
            control::OP_SCENE_FRAME_BEGIN => {
                frame.reset(u32::from(hdr.flags));
            }
            control::OP_SCENE_NODE_SET => {
                let Ok(set) = decode::<SceneNodeSetPayload>(payload) else {
                    log_line(&format!("HARNESS bad_payload uid={uid} op=SCENE_NODE_SET"));
                    break;
                };
                if set.op_id == scene_ops::ATRIUM_CORE_RECT {
                    frame.rect_count = frame.rect_count.saturating_add(1);
                }
            }
            control::OP_SCENE_NODE_CLEAR => {}
            control::OP_TEXT_RUN_INSTALL => {
                let Ok(tr) = decode::<TextRunInstallPayload>(payload) else {
                    log_line(&format!("HARNESS bad_payload uid={uid} op=TEXT_RUN_INSTALL"));
                    break;
                };
                let clean = sanitize_for_log(&tr.text);
                if frame.texts.len() < MAX_FRAME_TEXT_RUNS {
                    frame.texts.push(clean.clone());
                }
                log_line(&format!(
                    "HARNESS text_run window={} font={} text={clean}",
                    hdr.flags, tr.font_id
                ));
            }
            control::OP_SCENE_FRAME_END => {
                let win_id = if frame.in_frame {
                    frame.window_id
                } else {
                    u32::from(hdr.flags)
                };
                log_line(&format!(
                    "HARNESS frame_end window={win_id} rects={} text_runs={}",
                    frame.rect_count,
                    frame.texts.len()
                ));
                frame.in_frame = false;
            }
            control::OP_WINDOW_DESTROY => {
                let Ok(req) = decode::<WindowDestroyPayload>(payload) else {
                    log_line(&format!("HARNESS bad_payload uid={uid} op=WINDOW_DESTROY"));
                    break;
                };
                if owned_windows.contains(&req.window_id) {
                    owned_windows.retain(|&id| id != req.window_id);
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.windows.remove(&req.window_id);
                    st.drop_window_tokens(req.window_id);
                    st.refresh_latest_window();
                    log_line(&format!(
                        "HARNESS window_destroy id={} uid={uid}",
                        req.window_id
                    ));
                }
            }
            other => {
                if hdr.flags & flag::RESPONSE_EXPECTED != 0 {
                    let err = ErrorReply {
                        code: fresco_protocol::error_code::GENERIC,
                        message: format!("unsupported op {other:#x}"),
                    };
                    if let Ok(bytes) = encode(&err) {
                        let _ = send_envelope(
                            &wr,
                            other,
                            flag::IS_RESPONSE | flag::IS_ERROR,
                            &bytes,
                        );
                    }
                }
            }
        }
    }

    if !owned_windows.is_empty() {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        for id in owned_windows {
            st.windows.remove(&id);
            st.drop_window_tokens(id);
        }
        st.refresh_latest_window();
    }
    log_line(&format!("HARNESS fresco_disconnect uid={uid}"));
}

fn handle_activation_client(mut stream: UnixStream, state: Arc<Mutex<SharedState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Some(peer) = peer_uid(&stream) else {
        log_line("HARNESS activation_reject reason=no_peer_uid");
        return;
    };

    let mut buf = [0u8; MAX_ACTIVATION_PAYLOAD];
    let (hdr, payload) = match envelope::read_message(&mut stream, &mut buf) {
        Ok(msg) => msg,
        Err(e) => {
            log_line(&format!("HARNESS activation_read_err peer_uid={peer} err={e}"));
            return;
        }
    };

    if hdr.opcode_class != CLASS_DISPLAY {
        return;
    }

    let result = match hdr.op {
        activation::op::CONSUME => match postcard::from_bytes::<Consume>(payload) {
            Ok(req) => consume_prompt_token(&state, peer, req.presenter_uid, req.purpose, req.token),
            Err(_) => {
                log_line(&format!("HARNESS activation_bad_payload peer_uid={peer}"));
                return;
            }
        },
        activation::op::CONSUME_FRAME_PROMPT => {
            match postcard::from_bytes::<ConsumeFramePrompt>(payload) {
                Ok(req) => consume_prompt_token(
                    &state,
                    peer,
                    req.prompt.presenter_uid,
                    activation::purpose::PROMPT,
                    req.prompt.press,
                ),
                Err(_) => {
                    log_line(&format!("HARNESS activation_bad_payload peer_uid={peer}"));
                    return;
                }
            }
        }
        other => {
            log_line(&format!(
                "HARNESS activation_unknown_op peer_uid={peer} op={other:#x}"
            ));
            ConsumeResult::Refused {
                reason: activation::refusal::NOT_ALLOWED,
            }
        }
    };

    if let Ok(reply_bytes) = postcard::to_stdvec(&result) {
        if let Ok(len) = u32::try_from(reply_bytes.len()) {
            let reply_hdr = Header::new(CLASS_DISPLAY, hdr.op, flag::IS_RESPONSE, len);
            let _ = envelope::write_message(&mut stream, reply_hdr, &reply_bytes);
            let _ = stream.flush();
        }
    }
}

fn consume_prompt_token(
    state: &Arc<Mutex<SharedState>>,
    peer: u32,
    presenter_uid: u32,
    purpose: u8,
    token: Token,
) -> ConsumeResult {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    let expected_uid = st.sheet_uid;

    if token == activation::NONE {
        log_line(&format!(
            "HARNESS activation_consume peer_uid={peer} presenter_uid={presenter_uid} purpose={purpose} result=refused:none"
        ));
        return ConsumeResult::Refused {
            reason: activation::refusal::UNKNOWN,
        };
    }
    if purpose != activation::purpose::PROMPT {
        log_line(&format!(
            "HARNESS activation_consume peer_uid={peer} presenter_uid={presenter_uid} purpose={purpose} result=refused:wrong_purpose"
        ));
        return ConsumeResult::Refused {
            reason: activation::refusal::WRONG_KIND,
        };
    }
    if peer != expected_uid || presenter_uid != expected_uid {
        log_line(&format!(
            "HARNESS activation_consume peer_uid={peer} presenter_uid={presenter_uid} purpose=PROMPT expected_uid={expected_uid} result=refused:wrong_uid"
        ));
        return ConsumeResult::Refused {
            reason: activation::refusal::WRONG_UID,
        };
    }

    let Some(minted) = st.tokens.remove(&token) else {
        log_line(&format!(
            "HARNESS activation_consume peer_uid={peer} presenter_uid={presenter_uid} purpose=PROMPT result=refused:unknown_or_replay"
        ));
        return ConsumeResult::Refused {
            reason: activation::refusal::UNKNOWN,
        };
    };

    let valid_window = st
        .windows
        .get(&minted.window_id)
        .is_some_and(|w| w.owner_uid == presenter_uid && w.guard.is_some());
    if !valid_window || minted.owner_uid != presenter_uid {
        log_line(&format!(
            "HARNESS activation_consume peer_uid={peer} presenter_uid={presenter_uid} purpose=PROMPT window={} result=refused:wrong_window",
            minted.window_id
        ));
        return ConsumeResult::Refused {
            reason: activation::refusal::WRONG_WINDOW,
        };
    }

    log_line(&format!(
        "HARNESS activation_consume peer_uid={peer} presenter_uid={presenter_uid} purpose=PROMPT window={} result=ok",
        minted.window_id
    ));
    ConsumeResult::Ok {
        window_id: minted.window_id,
        kind: activation::kind::BUTTON,
        minted_ns: minted.minted_ns,
        drag_id: 0,
    }
}

fn point_in_guard(x: f32, y: f32, guard: [i32; 4]) -> bool {
    let [gx, gy, gw, gh] = guard;
    if !x.is_finite() || !y.is_finite() || gw <= 0 || gh <= 0 {
        return false;
    }
    let xf = f64::from(x);
    let yf = f64::from(y);
    let gx_f = f64::from(gx);
    let gy_f = f64::from(gy);
    let gx_end = gx_f + f64::from(gw);
    let gy_end = gy_f + f64::from(gh);
    xf >= gx_f && xf < gx_end && yf >= gy_f && yf < gy_end
}

fn handle_control_client(stream: UnixStream, state: Arc<Mutex<SharedState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some(peer) = peer_uid(&stream) else {
        return;
    };
    let expected_ctrl = state.lock().unwrap_or_else(|e| e.into_inner()).control_uid;
    if peer != expected_ctrl && peer != 0 {
        log_line(&format!("HARNESS control_denied peer_uid={peer}"));
        return;
    }

    let Ok(mut wr) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let n = match reader
            .by_ref()
            .take((MAX_CONTROL_LINE + 1) as u64)
            .read_line(&mut line)
        {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        if line.len() > MAX_CONTROL_LINE {
            let _ = writeln!(wr, "ERR line_too_long");
            break;
        }
        let cmd = line.trim();
        if cmd.is_empty() {
            continue;
        }
        let reply = process_control_cmd(cmd, &state);
        if writeln!(wr, "{reply}").is_err() || wr.flush().is_err() {
            break;
        }
    }
}

fn process_control_cmd(cmd: &str, state: &Arc<Mutex<SharedState>>) -> String {
    let parts: Vec<&str> = cmd.split_whitespace().collect();
    match parts.as_slice() {
        ["PING"] => "OK pong".into(),
        ["STATE"] => {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            match st.latest_window {
                Some(id) => match st.windows.get(&id).and_then(|w| w.guard) {
                    Some([x, y, w, h]) => format!("OK window={id} guard={x},{y},{w},{h}"),
                    None => format!("OK window={id} guard=none"),
                },
                None => "OK window=none guard=none".into(),
            }
        }
        ["CLICK", xs, ys, counted_s] => {
            let Ok(x) = xs.parse::<f32>() else {
                return "ERR bad_x".into();
            };
            let Ok(y) = ys.parse::<f32>() else {
                return "ERR bad_y".into();
            };
            if !x.is_finite() || !y.is_finite() {
                return "ERR non_finite_coord".into();
            }
            let counted = match *counted_s {
                "0" => false,
                "1" => true,
                _ => return "ERR bad_counted".into(),
            };
            inject_click(state, x, y, counted)
        }
        _ => "ERR unknown_command".into(),
    }
}

fn inject_click(state: &Arc<Mutex<SharedState>>, x: f32, y: f32, counted: bool) -> String {
    let (window_id, writer, activation_tok, guard_opt) = {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(win_id) = st.latest_window else {
            return "ERR no_active_window".into();
        };
        let Some(win) = st.windows.get(&win_id) else {
            return "ERR no_active_window".into();
        };
        let writer = Arc::clone(&win.writer);
        let owner_uid = win.owner_uid;
        let guard_opt = win.guard;

        if !counted {
            (win_id, writer, activation::NONE, guard_opt)
        } else {
            let Some(guard) = guard_opt else {
                log_line(&format!(
                    "HARNESS control_click_refused window={win_id} x={x} y={y} reason=no_guard"
                ));
                return "ERR no_guard".into();
            };
            if !point_in_guard(x, y, guard) {
                log_line(&format!(
                    "HARNESS control_click_refused window={win_id} x={x} y={y} guard={},{},{},{} reason=outside_guard",
                    guard[0], guard[1], guard[2], guard[3]
                ));
                return "ERR outside_guard".into();
            }
            if st.tokens.len() >= MAX_PENDING_TOKENS {
                return "ERR token_table_full".into();
            }
            let tok = match mint_token() {
                Ok(t) => t,
                Err(_) => return "ERR rng_failed".into(),
            };
            let minted_ns = st.elapsed_ns();
            st.tokens.insert(
                tok,
                MintedToken {
                    window_id: win_id,
                    owner_uid,
                    minted_ns,
                },
            );
            (win_id, writer, tok, Some(guard))
        }
    };

    let press = InputPointerButtonEvent {
        window_id,
        x,
        y,
        button: 1,
        pressed: true,
        modifiers: 0,
        activation: activation_tok,
    };
    let release = InputPointerButtonEvent {
        window_id,
        x,
        y,
        button: 1,
        pressed: false,
        modifiers: 0,
        activation: activation::NONE,
    };
    let Ok(press_bytes) = encode(&press) else {
        return "ERR encode_press".into();
    };
    let Ok(release_bytes) = encode(&release) else {
        return "ERR encode_release".into();
    };
    if send_envelope(
        &writer,
        control::EV_INPUT_POINTER_BUTTON,
        flag::ASYNC_EVENT,
        &press_bytes,
    )
    .is_err()
    {
        return "ERR send_press".into();
    }
    let _ = send_envelope(
        &writer,
        control::EV_INPUT_POINTER_BUTTON,
        flag::ASYNC_EVENT,
        &release_bytes,
    );

    if counted {
        if let Some([gx, gy, gw, gh]) = guard_opt {
            log_line(&format!(
                "HARNESS control_click window={window_id} x={x} y={y} counted=1 guard={gx},{gy},{gw},{gh}"
            ));
        }
        "OK counted".into()
    } else {
        log_line(&format!(
            "HARNESS control_click window={window_id} x={x} y={y} counted=0"
        ));
        "OK uncounted".into()
    }
}

fn bind_socket(path: &Path, mode: u32) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

fn parse_config() -> Result<(PathBuf, PathBuf, PathBuf, u32), String> {
    let mut fresco = env::var_os("FRESCO_SOCKET").map(PathBuf::from);
    let mut activation = env::var_os("ACTIVATION_SOCKET").map(PathBuf::from);
    let mut control = env::var_os("CONTROL_SOCKET").map(PathBuf::from);
    let mut sheet_uid = match env::var("HARNESS_SHEET_UID") {
        Ok(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid HARNESS_SHEET_UID: {raw:?}"));
            }
            raw.parse::<u32>()
                .map_err(|_| format!("invalid HARNESS_SHEET_UID: {raw:?}"))?
        }
        Err(env::VarError::NotPresent) => DEFAULT_SHEET_UID,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("HARNESS_SHEET_UID is not valid UTF-8".into());
        }
    };

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let flag_name = args[i].as_str();
        let next = args
            .get(i + 1)
            .ok_or_else(|| format!("{flag_name} requires a value"))?;
        match flag_name {
            "--fresco" => fresco = Some(PathBuf::from(next)),
            "--activation" => activation = Some(PathBuf::from(next)),
            "--control" => control = Some(PathBuf::from(next)),
            "--sheet-uid" => {
                sheet_uid = next
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --sheet-uid: {next:?}"))?;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        i += 2;
    }

    let fresco = fresco.ok_or("FRESCO_SOCKET or --fresco is required")?;
    let activation = activation.ok_or("ACTIVATION_SOCKET or --activation is required")?;
    let control = control.ok_or("CONTROL_SOCKET or --control is required")?;
    Ok((fresco, activation, control, sheet_uid))
}

fn main() {
    let (fresco_path, activation_path, control_path, sheet_uid) = match parse_config() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("fresco_sheet_harness: {e}");
            std::process::exit(2);
        }
    };

    let fresco_listener = match bind_socket(&fresco_path, 0o666) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("fresco_sheet_harness: bind {}: {e}", fresco_path.display());
            std::process::exit(1);
        }
    };
    let activation_listener = match bind_socket(&activation_path, 0o666) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "fresco_sheet_harness: bind {}: {e}",
                activation_path.display()
            );
            std::process::exit(1);
        }
    };
    let control_listener = match bind_socket(&control_path, 0o600) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("fresco_sheet_harness: bind {}: {e}", control_path.display());
            std::process::exit(1);
        }
    };

    let state = Arc::new(Mutex::new(SharedState::new(sheet_uid, current_euid())));
    log_line(&format!(
        "HARNESS ready fresco={} activation={} control={} sheet_uid={sheet_uid}",
        fresco_path.display(),
        activation_path.display(),
        control_path.display()
    ));

    let act_state = Arc::clone(&state);
    let act_thread = thread::spawn(move || {
        for stream in activation_listener.incoming().flatten() {
            let st = Arc::clone(&act_state);
            let _ = thread::Builder::new()
                .name("activation".into())
                .spawn(move || handle_activation_client(stream, st));
        }
    });

    let ctrl_state = Arc::clone(&state);
    let ctrl_thread = thread::spawn(move || {
        for stream in control_listener.incoming().flatten() {
            let st = Arc::clone(&ctrl_state);
            let _ = thread::Builder::new()
                .name("control".into())
                .spawn(move || handle_control_client(stream, st));
        }
    });

    for stream in fresco_listener.incoming().flatten() {
        let st = Arc::clone(&state);
        let _ = thread::Builder::new()
            .name("fresco-client".into())
            .spawn(move || handle_fresco_client(stream, st));
    }

    let _ = act_thread.join();
    let _ = ctrl_thread.join();
}
