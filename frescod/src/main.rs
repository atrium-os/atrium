//! frescod — Fresco scene-server daemon.
//!
//! Wires the M2 envelope-based stack onto real FreeBSD scanout:
//!
//!   aqueduct::Connection (envelope transport, per-client thread pair)
//!   ↓
//!   fresco_scene_server::EnvelopeFrontend (per-window scene state)
//!   ↓ (extract_rect_nodes / extract_texture_batches, merged in z-order)
//!   fresco_vulkan::HeadlessRenderer (compute + indirect draw)
//!   ↓ (read_pixels, BGRA8)
//!   atrium_gpu::amd::Scanout (CPU staging BO -> CP DMA -> one of two VRAM BOs;
//!   the default compute renderer and FRESCOD_RENDERER=gpu replace the Vulkan
//!   stage; gpu's kernels, compiled for the device's architecture, write the
//!   VRAM BO directly, see render_backend.rs)
//!   ↓ (the copy signals a syncobj)
//!   atrium_gpu::amd::Display::commit (BO fd, in-fence = the copy, out-fence = flip done)
//!
//! Double-buffered: each frame goes into the buffer that is not on screen,
//! the flip waits for the copy (in-fence) and latches at vblank, and the next
//! frame doesn't start until the previous flip landed (out-fence). That paces
//! presents to the display's refresh, never faster, without a timer.
//!
//! The legacy tiny-skia / 128-byte / CommandFrontend path was removed
//! at the M2.7 cutover. Several monitors make one desktop (heads.rs,
//! outputs.rs).
//!
//! Multi-window composition: per frame, walk WM z-order; for each
//! window, take its `WindowSceneState` rect/texture nodes, translate
//! by `window.pos`, accumulate into one merged rect/texture set, then
//! issue one `HeadlessRenderer::render_to_buffer()`. Texture slot
//! collisions across windows are not yet handled (M3+); typical
//! single-window apps render correctly.

#![deny(clippy::undocumented_unsafe_blocks)]

mod activation;
mod bootfb_scanout;
mod broker_client;
mod caps;
mod credential;
mod presentation;
use presentation::GuardFrame;
mod drag;
mod notify;
mod injector_reader;
mod laminar;
use fresco_render_core::pack;
mod tactus_client;
mod redraw;
mod render_backend;
use fresco_render_core::sprites;
mod socket_server;
mod fenrec;
mod split;
mod gpu_app;
mod chrome;
mod route;
mod screen;
mod hdr;
mod heads;
mod outputs;
mod video;
mod capture;
mod span;

/// Top strip reservation in points: `0` when the unified `38 pt` top bar
/// (`forum-bar` + centered compositor trusted capsule) is enabled, or
/// `chrome::STRIP_PT` (`24 pt`) if `FRESCOD_UNIFIED_BAR=0`.
pub(crate) fn strip_pt_from_env() -> u32 {
    match std::env::var("FRESCOD_UNIFIED_BAR").ok().as_deref() {
        Some("0") => chrome::STRIP_PT,
        _ => 0,
    }
}
mod lock;
mod viewed;
mod frame_stats;
mod game_mode;

use atrium_gpu::amd::{Display, EventWatch, ModeV2, OutputCommit, MODE_PREFERRED, NOTE_HOTPLUG, NOTE_RESET};

use fresco_scene_server::cas::store::CasStore;
use fresco_scene_server::command::envelope_frontend::EnvelopeFrontend;
use fresco_scene_server::scene::graph::SceneGraph;
use fresco_scene_server::scene::slots::SlotTable;
use fresco_scene_server::window::Compositor;
use fresco_vulkan::HeadlessRenderer;

use render_backend::{Backend, ScreenInput, WindowFrame};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long to wait for a flip to land before giving up on the display.
/// FRESCOD_FLIP_TIMEOUT_MS overrides it: a GPU renderer on gpusim takes
/// tens of seconds per 1080p frame.
const FLIP_TIMEOUT_MS: u32 = 2000;

fn flip_timeout_ms() -> u32 {
    std::env::var("FRESCOD_FLIP_TIMEOUT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(FLIP_TIMEOUT_MS)
}

fn main() -> std::io::Result<()> {
    let _ = env_logger::try_init();
    frame_stats::init();

    // A shipped frescod never runs a development mode that would put
    // clients' scenes back in this process (officina.md §10.5).
    let argv0 = std::env::args().next().unwrap_or_default();
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if let Err(e) = fresco_split::production::check(euid, &argv0, |k| std::env::var(k).ok()) {
        eprintln!("frescod: {e}");
        std::process::exit(78); // EX_CONFIG
    }

    // The app GPU channel alone, with no display or renderer: for testing
    // the channel (atrium-gpu-fuzz) on a machine that cannot compose.
    if std::env::var_os("FRESCOD_GPU_ONLY").is_some() {
        let p = std::env::var("FRESCOD_GPU_SOCK").map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco-gpu/fresco-gpu.sock"));
        eprintln!("frescod: WARNING: FRESCOD_GPU_ONLY: serving only the GPU channel, no display");
        gpu_app::serve(&p)?;
        loop {
            std::thread::park();
        }
    }

    // Headless compositor mode: same multi-window pipeline, but read the composited
    // frame back to a PNG instead of scanning out — captures the assembled (jailed)
    // desktop with no GPU/display device. Used for the end-to-end jailed-desktop run.
    // GPU renderer check (no display): both renderers draw the same
    // scenes on the device and the screens are compared.
    if let Ok(prefix) = std::env::var("FRESCOD_GPU_CHECK") {
        let code = render_backend::gpu_check::run_check(&prefix).map_err(io_other)?;
        std::process::exit(code);
    }

    if let Ok(png) = std::env::var("FRESCOD_HEADLESS_PNG") {
        return run_headless(&png);
    }

    let bootfb_dev = match bootfb_scanout::select_scanout_from_env().map_err(io_other)? {
        (bootfb_scanout::ScanoutMode::BootFb, dev) => return bootfb_scanout::run_bootfb(&dev),
        (bootfb_scanout::ScanoutMode::Display, dev) => dev,
    };

    /* ── Display + scanout (GPU ABI 'A' + display ABI v2) ────────────
     * The GPU and display are decoupled and share only fds: frescod has no
     * raw /dev/atrium-gpu0 in [atrium_display=23], so it obtains its
     * ATRIUM_GPU_CLIENT_COMPOSITOR fd from atrium-gpu-brokerd (1.5 s bounded
     * backoff). If the broker is unavailable and /dev/atrium-bootfb0 exists
     * (and FRESCOD_SCANOUT did not force display), fall back cleanly to
     * BootFb so the login/recovery screen stays usable (gpu-brokerd.md §3.2.2). */
    let gpu = match broker_client::mint_compositor_gpu() {
        Ok(g) => g,
        Err(e) => {
            let forced_display = std::env::var("FRESCOD_SCANOUT")
                .ok()
                .map(|v| {
                    let t = v.trim();
                    t.eq_ignore_ascii_case("display")
                        || t.eq_ignore_ascii_case("gpu")
                        || t.eq_ignore_ascii_case("native")
                })
                .unwrap_or(false);
            if !forced_display && std::path::Path::new(&bootfb_dev).exists() {
                eprintln!(
                    "frescod: gpu-brokerd compositor mint failed ({e}); falling back to BootFb ({bootfb_dev})"
                );
                return bootfb_scanout::run_bootfb(&bootfb_dev);
            }
            return Err(e);
        }
    };
    let vm = gpu.create_vm()?;
    let dpy = Display::open()?;

    /* The monitors (display ABI 3.0): every connected output is a head,
     * lit together in one atomic commit (heads.rs). Output 0 takes
     * FRESCOD_MODE (WxH or WxH@Hz) if its monitor offers it; every monitor
     * else gets the mode remembered for this set of monitors, or its
     * preferred one. The desktop is the bounding box of the heads'
     * viewports (outputs.rs); the renderer draws it once per frame. A WM can
     * switch output 0's mode (OP_WM_SET_DISPLAY_MODE), and hotplugs re-pick
     * once they settle. */
    let cx = heads::Ctx { gpu: &gpu, vm: &vm, dpy: &dpy };
    let mut heads: Vec<heads::Head> = Vec::new();
    let mut remembered: HashMap<outputs::DisplaySet, outputs::Arrangement> = HashMap::new();
    /* Monitor UI sizes the session set (OP_WM_SET_OUTPUT_UI_SIZE), by
     * identity (resolution-independence.md §4.2). */
    let mut scales: HashMap<u64, u32> = HashMap::new();
    /* Which monitor mirrors which, remembered per set of monitors
     * (OP_WM_MIRROR_OUTPUT): (mirror, source) identities. */
    let mut mirrors_memo: HashMap<outputs::DisplaySet, Vec<(u64, u64)>> = HashMap::new();
    /* Re-modes still to do: a mirror going to its source's size, or back
     * to its own preferred mode. */
    let mut remodes: Vec<(u32, (u32, u32, u32))> = Vec::new();
    let mut tracker = outputs::Tracker::default();
    /* A fullscreen window spanning monitors (fresco-span.md), and when a
     * held-out member may rejoin. */
    let mut span: Option<span::Span> = None;
    let mut span_recheck: Option<Instant> = None;
    /* Direct scanout of a span (fresco-span.md §5): the strip shows for a
     * while after the span starts or the focus moves (`strip_until`, from
     * the focus last seen); the source of the members' last frame; and
     * what was last logged about it. */
    let mut strip_until: Option<Instant> = None;
    let mut span_focus: Option<Option<u16>> = None;
    let mut last_direct: Option<span::Direct> = None;
    let mut direct_said: Option<&'static str> = None;
    /* The gpu renderer can't encode HDR; corrected below once it exists. */
    let guess_hdr = std::env::var("FRESCOD_RENDERER").map_or(true, |v| v != "gpu");
    let seen = seen_outputs(&dpy)?;
    heads::reconfigure(&cx, &mut heads, &seen, &[], wanted_mode(), &remembered, guess_hdr)?;
    if heads.is_empty() {
        return Err(io_other("display: no monitor, or its EDID lists no modes"));
    }
    remember(&heads, &mut remembered, &mut mirrors_memo);
    let (mut dw, mut dh) = desktop_of(&heads);
    let mut refresh = fastest(&heads);
    screen::set(dw, dh, refresh);

    /* Frame deadline = one vblank interval of the fastest monitor (refresh
     * is milli-Hz, so the period in ns is 1e12 / refresh_mHz). The
     * compositor stamps its scanout copies with this so the GPU scheduler
     * serves them ahead of background work — they make their vblank under
     * contention (the GPU side of the frame-pacing deadline, matching the
     * CPU-side vblank deadline frescod already sponsors). */
    let mut frame_deadline_ns = frame_deadline(refresh);
    /* Reusable CPU framebuffer the renderer's desktop frame is read into;
     * each head's part is cropped from it and uploaded into that head's
     * VRAM scanout (DMA copy). One head uploads it whole. */
    let mut framebuffer = vec![0u8; dw as usize * dh as usize * 4];

    /* ── Renderer (FRESCOD_RENDERER: compute (default) | gpu | vulkan) ── */
    let mut renderer = Backend::from_env(dw, dh, Some(&vm), load_bundles)
        .map_err(io_other)?;
    eprintln!("frescod: renderer {}", renderer.name());
    /* The gpu renderer draws one screen straight into scanout: with several
     * monitors the desktop goes through Tier-2 instead. */
    let gpu_wanted = renderer.is_gpu();
    if heads.len() > 1 && renderer.fall_back_to_cpu(dw, dh).map_err(io_other)? {
        eprintln!("frescod: {} monitors: renderer -> {} (the gpu renderer drives one)", heads.len(), renderer.name());
    }
    if !renderer.can_hdr() {
        for h in heads.iter_mut().filter(|h| h.hdr_on) {
            h.hdr_on = apply_hdr(&dpy, h.output, &h.conn, false, Some(true));
        }
    }

    /* ── Shared scene-server state ───────────────────────────────── */
    let cas   = Arc::new(Mutex::new(CasStore::new()));
    let scene = Arc::new(Mutex::new(SceneGraph::new()));
    let slots = Arc::new(Mutex::new(SlotTable::new()));
    let comp  = Arc::new(Mutex::new(Compositor::new_with_window0(scene, slots)));
    comp.lock().unwrap().mint_embed_tokens = true; // limen.md §5

    /* DisplayEvent sink: compositor pushes window events, tactus_client
     * pushes keyboard events; fan-out thread encodes + broadcasts to
     * all per-connection writer mpscs. Senders are cheaply cloneable
     * so each producer keeps its own. */
    let (ev_tx, ev_rx) = mpsc::channel();
    comp.lock().unwrap().set_event_sink(ev_tx.clone());

    let frontend = Arc::new(Mutex::new(EnvelopeFrontend::new(cas, comp.clone())));
    frontend.lock().unwrap().set_notification_may(Some(Box::new(notify::may)));
    frontend.lock().unwrap().set_chrome_may(Some(Box::new(notify::chrome_may)));
    frontend.lock().unwrap().set_hud_may(Box::new(notify::hud_may));
    /* Publish the desktop's size, so clients can ASK (OP_DISPLAY_INFO)
     * rather than each assuming a screen size, and output 0's modes. */
    frontend.lock().unwrap().set_display_mode(dw, dh, refresh);
    publish_output0(&frontend, &dpy, &heads);
    publish_outputs(&frontend, &heads, &scales, span.as_ref());

    /* ── Socket server ───────────────────────────────────────────── */
    let sock_path = std::env::var("FRESCOD_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco/fresco.sock"));
    let wm_sock = Some(std::env::var("FRESCOD_WM_SOCK").map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco-wm/fresco-wm.sock")));
    /* Task #25: damage signal shared by every producer (socket ops,
     * input, compositor events) and consumed by the display loop so it
     * recomposes on change instead of spinning at TARGET_FPS. */
    let redraw = redraw::RedrawSignal::new();
    activation::set_redraw(redraw.clone());
    lock::watch(comp.clone(), redraw.clone(), notify::shown);
    viewed::set_redraw(redraw.clone());
    let _ = socket_server::CHROME_PRESS.set(viewed::press_live);
    route::watch(redraw.clone());
    /* Video layers (fresco-video.md): composed as pixels, so only by
     * the compute renderer; with another, creating one is refused. */
    if renderer.takes_pixels() {
        let _ = fresco_scene_server::video::SINK.set(Box::new(video::Direct { redraw: redraw.clone() }));
    }
    let split = split::Broker::from_env(comp.clone(), redraw.clone(), (dw, dh, refresh), renderer.takes_frames(), renderer.wants_pixels());

    let event_subs = socket_server::spawn(
        socket_server::Shared {
            frontend: frontend.clone(),
            lane: None,
            redraw: redraw.clone(),
            hand_off: split.as_ref().map(|b| b.hand_off()),
        },
        &sock_path,
        wm_sock.as_deref(),
    )?;
    if let Some(b) = &split {
        frontend.lock().unwrap().set_strip_pt(strip_pt_from_env());
        b.set_subs(event_subs.clone());
        if let Ok(p) = std::env::var("FRESCOD_CHROME_SOCK") {
            b.serve_chrome(Path::new(&p))?;
        }
        if let Some(p) = fenestra_sock() {
            b.serve_fenestra(&p, fenestra_uids()?, ev_tx.clone())?;
        }
    }
    if let Ok(p) = std::env::var("FRESCOD_GPU_SOCK") {
        gpu_app::serve(Path::new(&p))?;
    }
    let gm_sock = game_mode::default_socket_path();
    if let Err(e) = game_mode::serve(
        &gm_sock,
        Some(Box::new({
            let r = redraw.clone();
            move || r.wake()
        })),
    ) {
        eprintln!("frescod: game-mode socket {} unavailable ({e}); continuing without KEEP_SCREEN_ON socket", gm_sock.display());
    }
    socket_server::install_embed_client(socket_server::Shared {
        frontend: frontend.clone(),
        lane: None,
        redraw: redraw.clone(),
        hand_off: split.as_ref().map(|b| b.hand_off()),
    }, event_subs.clone());
    socket_server::spawn_event_fanout(ev_rx, event_subs, redraw.clone(), comp.clone());
    activation::start(comp.clone());
    drag::install(comp.clone());

    let ev_main = ev_tx.clone();	/* EV_DISPLAY_CHANGED on a mode switch */
    /* Device input comes only from tactusd (Tactus, docs/spec/atrium-input.md):
     * frescod parses no device reports and its jail has no input nodes. */
    tactus_client::spawn(ev_tx.clone(), comp.clone(), tactus_client::socket(), (dw, dh));
    /* Synthetic input injection (dev/test harness): feeds the same event sink as
     * the HID readers, so scripted input routes through hit-test/focus identically.
     * Lets us drive the input loop without an HID device. */
    if let Ok(sock) = std::env::var("FRESCOD_INPUT_SOCK") {
        injector_reader::spawn(ev_tx, comp.clone(), dw, dh, sock);
    }

    /* ── Device resets (GPU ABI v2.1 §10.3) ──────────────────────────
     * A device reset can wipe VRAM, the frames on screen included. The
     * display tells us with a NOTE_RESET kqueue event; a thread waits on it
     * and wakes the frame loop, which re-presents at once instead of at the
     * next heartbeat. The gpu renderer falls back to Tier-2 for the
     * recovery, since its GPU state may be gone, and goes back to the GPU
     * once no reset has come for GPU_BACK_AFTER. */
    /* Hotplug (display ABI 3.0): a monitor came, went or was swapped on
     * any output. The same thread counts those; the frame loop waits for a
     * burst to settle (outputs::SETTLE), then reconfigures the heads. */
    const GPU_BACK_AFTER: Duration = Duration::from_secs(5);
    let reset_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let hotplugs = Arc::new(std::sync::atomic::AtomicU64::new(0));
    match EventWatch::new(&dpy, NOTE_RESET | NOTE_HOTPLUG) {
        Ok(watch) => {
            let (gen, hp, rd) = (reset_gen.clone(), hotplugs.clone(), redraw.clone());
            std::thread::Builder::new().name("display-events".into()).spawn(move || loop {
                match watch.wait(None) {
                    Ok(Some(ev)) => {
                        if ev.reset {
                            gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        if ev.hotplug {
                            hp.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        rd.wake();
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("frescod: display event watch stopped: {e}");
                        return;
                    }
                }
            })?;
        }
        Err(e) => eprintln!("frescod: no display events ({e}); a reset repaints at the next heartbeat, hotplug is not seen"),
    }
    let mut handled_gen: u64 = 0;
    let mut handled_hotplugs: u64 = 0;
    let mut hotplug_pending = false;
    let mut recheck_at: Option<Instant> = None;
    let mut gpu_back_at: Option<Instant> = None;
    let hdr_enc = hdr::Encoder::new();

    /* ── Damage-driven present (task #25) ────────────────────────────
     * Recompose + flip only when a producer signalled `redraw`; otherwise
     * block indefinitely. The display engine scans out the VRAM BOs on its
     * own, and unconditional periodic flips keep the GPU's submit-inactivity
     * timer (`SI_SUBMIT_INACTIVITY_MS`) from reaching GfxOff. Bursts of
     * damage between frame boundaries coalesce into one render (last_gen
     * jumps ahead), capping present rate at the fastest monitor's refresh.
     * `FRESCOD_IDLE_HEARTBEAT_MS` can optionally re-enable a diagnostic
     * periodic heartbeat.
     *
     * Each head is paced on its own: a frame goes to every head whose last
     * flip has landed; a head still showing its previous flip (a slower
     * monitor) is marked stale and gets the newest desktop frame as soon
     * as it lands, without a re-render. */
    let base_heartbeat = idle_heartbeat_from_env();
    /* How often to look whether a window's GPU raster has landed. */
    const RASTER_POLL: Duration = Duration::from_millis(2);
    /* How often to look at stale heads while idle. */
    const STALE_POLL: Duration = Duration::from_millis(2);
    /* When diagnostic `FRESCOD_IDLE_HEARTBEAT_MS` is enabled on a slow
     * renderer, scale the interval to measured render cost so idle
     * overhead stays bounded (~1/8 of one core worst-case). */
    const HEARTBEAT_COST_FACTOR: u32 = 8;
    let mut heartbeat = base_heartbeat;
    let mut slow_render_warned = false;
    let mut last_gen: u64 = 0;
    let mut next_compose_seq: u64 = 1;
    let mut active_compose_seq: Option<u64> = None;              /* 0 != initial 1 -> render frame 0 */
    /* Viewed from elsewhere: the viewer's output while viewed (from the
     * link), the one the desktop has now, and whether a monitor change
     * just put the monitors' layout back under it. */
    let mut viewer_output: Option<(u32, u32, u32)> = None;
    let mut desk_remote: Option<(u32, u32, u32)> = None;
    let mut desk_reapply = false;
    /* Frame 0 renders immediately because `RedrawSignal::new()` starts at 1
     * while `last_gen = 0`. */
    let mut last_render = Instant::now();
    let mut last_present_ns = 0u64;
    let mut was_blanked = false;
    let mut handled_resume_gen = game_mode::resume_generation();
    let island_idle = island_idle_timeout();
    loop {
        let next_island = socket_server::retire_idle_islands(&comp, island_idle);
        let gen = reset_gen.load(std::sync::atomic::Ordering::SeqCst);
        let reset_due = gen != handled_gen;
        if reset_due {
            handled_gen = gen;
            eprintln!("frescod: device reset ({gen} seen): re-presenting the screen");
            match renderer.fall_back_to_cpu(dw, dh) {
                Ok(true) => {
                    eprintln!("frescod: renderer -> {} until the GPU stays up", renderer.name());
                    gpu_back_at = Some(Instant::now() + GPU_BACK_AFTER);
                }
                Ok(false) => {
                    if gpu_back_at.is_some() {
                        gpu_back_at = Some(Instant::now() + GPU_BACK_AFTER);
                    }
                }
                Err(e) => return Err(io_other(format!("Tier-2 fallback after reset: {e}"))),
            }
        }
        if gpu_back_at.is_some_and(|t| Instant::now() >= t) {
            gpu_back_at = None;
            if heads.len() == 1 {
                match renderer.back_to_gpu(&vm, dw, dh) {
                    Ok(()) => eprintln!("frescod: GPU stayed up; renderer -> {}", renderer.name()),
                    Err(e) => eprintln!("frescod: GPU renderer not back ({e}); staying on Tier-2"),
                }
            }
        }

        /* Hotplugs: note which heads lost their monitor at once (they stop
         * flipping), and reconfigure once the burst has settled. A WM's
         * mode request, or a grace running out, reconfigures at once. */
        let now = Instant::now();
        let hp = hotplugs.load(std::sync::atomic::Ordering::SeqCst);
        if hp != handled_hotplugs {
            handled_hotplugs = hp;
            tracker.hotplug(now);
            hotplug_pending = true;
            if let Ok(seen) = seen_outputs(&dpy) {
                mark_present(&mut heads, &seen);
                if let Some(s) = span.as_mut() {
                    span_recheck = span_attach(s, &dpy, &heads, &seen, &ev_main, now);
                }
                publish_outputs(&frontend, &heads, &scales, span.as_ref());
            }
        }
        /* A held-out span member that has stayed up rejoins. */
        if span_recheck.is_some_and(|t| now >= t) {
            span_recheck = None;
            if let (Some(s), Ok(seen)) = (span.as_mut(), seen_outputs(&dpy)) {
                span_recheck = span_attach(s, &dpy, &heads, &seen, &ev_main, now);
            }
            publish_outputs(&frontend, &heads, &scales, span.as_ref());
        }
        let mut changed = false;
        /* A WM mirroring a monitor (OP_WM_MIRROR_OUTPUT), or stopping. */
        for r in frontend.lock().unwrap().take_mirror_requests() {
            if span.is_some() {
                eprintln!("frescod: mirroring refused: a window spans monitors");
                continue;
            }
            match set_mirror(&mut heads, r.identity, r.of) {
                Ok(remode) => {
                    remodes.extend(remode);
                    heads::arrange(&mut heads, &remembered);
                    changed = true;
                }
                Err(e) => eprintln!("frescod: mirroring refused: {e}"),
            }
        }
        let mut requests: Vec<(u32, (u32, u32, u32))> = std::mem::take(&mut remodes);
        if let Some(r) = frontend.lock().unwrap().take_mode_request() {
            requests.retain(|q| q.0 != 0);
            requests.push((0, r));
        }
        let settled = hotplug_pending && tracker.settled(now);
        let regrace = recheck_at.is_some_and(|t| now >= t);
        if settled || regrace || !requests.is_empty() {
            if settled {
                hotplug_pending = false;
            }
            recheck_at = None;
            let before = outputs::display_set(heads.iter().map(|h| h.identity));
            /* Under a span the monitors go back to their places first; the
             * span is laid out again over whatever is left. */
            if let Some(s) = &span {
                s.unplace(&mut heads);
            }
            match reconfigure_heads(&cx, &mut heads, &mut tracker, &remembered, &requests, renderer.can_hdr()) {
                Ok((true, again)) => {
                    recheck_at = again;
                    changed = true;
                    /* Another set of monitors: mirror as this set was left. */
                    let set = outputs::display_set(heads.iter().map(|h| h.identity));
                    if set != before {
                        /* Exactly as remembered: mirrors this set didn't
                         * have stop (first, so a former mirror can be a
                         * source again), then the remembered ones start. */
                        if let Some(pairs) = mirrors_memo.get(&set).cloned() {
                            let ids: Vec<(u64, Option<u64>)> = heads.iter().map(|h| (h.identity, h.mirror_of)).collect();
                            for &(id, cur) in &ids {
                                let want = pairs.iter().find(|p| p.0 == id).map(|p| p.1);
                                if cur.is_some() && cur != want {
                                    if let Ok(remode) = set_mirror(&mut heads, id, 0) {
                                        remodes.extend(remode);
                                    }
                                }
                            }
                            for &(m, src) in &pairs {
                                if heads.iter().any(|h| h.identity == m && h.mirror_of != Some(src)) {
                                    if let Ok(remode) = set_mirror(&mut heads, m, src) {
                                        remodes.extend(remode);
                                    }
                                }
                            }
                            heads::arrange(&mut heads, &remembered);
                        }
                    }
                }
                Ok((false, again)) => recheck_at = again,
                Err(e) => eprintln!("frescod: display reconfiguration failed ({e}); staying"),
            }
            if let Some(mut s) = span.take() {
                match s.relayout(&mut heads).and_then(|()| {
                    s.unify_hdr(&dpy, &mut heads);
                    s.lock(&dpy, &heads)
                }) {
                    Ok(()) => {
                        frontend.lock().unwrap().set_span_moved(s.moved());
                        span = Some(s);
                    }
                    Err(e) => {
                        eprintln!("frescod: span over: {e}");
                        end_span(s, &cx, &mut heads, &mut tracker, &remembered, &frontend, &ev_main, renderer.can_hdr());
                    }
                }
                changed = true;
            }
            publish_output0(&frontend, &dpy, &heads);
        }
        /* A window spanning monitors (OP_WM_SPAN_GROUP), or a span ending:
         * Forum un-zoomed it, or the window is gone. */
        let gone = span.as_ref().is_some_and(|s| {
            u16::try_from(s.window_id).map_or(true, |id| !comp.lock().unwrap().windows.contains_key(&id))
        });
        let span_reqs = frontend.lock().unwrap().take_span_requests();
        if gone || !span_reqs.is_empty() {
            if let Some(s) = span.take() {
                end_span(s, &cx, &mut heads, &mut tracker, &remembered, &frontend, &ev_main, renderer.can_hdr());
                changed = true;
            }
            if let Some(r) = span_reqs.last().filter(|r| r.window_id != 0 && !r.members.is_empty()) {
                match start_span(r, &cx, &mut heads, &mut tracker, &remembered, &frontend, &ev_main, renderer.can_hdr()) {
                    Ok(s) => {
                        let at: Vec<String> = heads.iter().filter(|h| s.is_member(h.identity))
                            .map(|h| format!("output {} at {},{}", h.output, h.vp.x, h.vp.y)).collect();
                        eprintln!("frescod: window {} spans {}", s.window_id, at.join(", "));
                        span = Some(s);
                    }
                    Err(e) => eprintln!("frescod: span refused: {e}"),
                }
                changed = true;
            }
        }
        /* A WM setting a monitor's UI size (OP_WM_SET_OUTPUT_UI_SIZE):
         * kept by monitor, wherever it is plugged and at any mode; 0 goes
         * back to the monitor's default. */
        for r in frontend.lock().unwrap().take_ui_size_requests() {
            if r.ui_size_milli == 0 {
                scales.remove(&r.identity);
            } else {
                scales.insert(r.identity, r.ui_size_milli);
            }
            eprintln!("frescod: monitor {:016x} UI size {}", r.identity,
                if r.ui_size_milli == 0 { "default".to_string() } else { format!("{:.3}", f64::from(r.ui_size_milli) / 1000.0) });
            changed = true;
        }
        /* A WM moving monitors on the desktop (OP_WM_ARRANGE_OUTPUTS). */
        let placements = frontend.lock().unwrap().take_arrange_request();
        if let Some(pl) = placements.filter(|_| {
            if span.is_some() {
                eprintln!("frescod: monitor arrangement refused: a window spans monitors");
            }
            span.is_none()
        }) {
            match place_outputs(&mut heads, &pl) {
                Ok(()) => {
                    let at: Vec<String> = heads.iter().map(|h| format!("output {} at {},{}", h.output, h.vp.x, h.vp.y)).collect();
                    eprintln!("frescod: monitors arranged: {}", at.join(", "));
                    changed = true;
                }
                Err(e) => eprintln!("frescod: monitor arrangement refused: {e}"),
            }
        }
        if changed {
            let (nw, nh) = desktop_of(&heads);
            refresh = fastest(&heads);
            frame_deadline_ns = frame_deadline(refresh);
            if (nw, nh) != (dw, dh) {
                renderer.resize(&vm, nw, nh, load_bundles).map_err(io_other)?;
                framebuffer = vec![0u8; nw as usize * nh as usize * 4];
                (dw, dh) = (nw, nh);
            }
            if heads.len() > 1 && renderer.fall_back_to_cpu(dw, dh).map_err(io_other)? {
                eprintln!("frescod: {} monitors: renderer -> {} (the gpu renderer drives one)",
                    heads.len(), renderer.name());
            } else if heads.len() == 1 && gpu_wanted && !renderer.is_gpu() && gpu_back_at.is_none() {
                match renderer.back_to_gpu(&vm, dw, dh) {
                    Ok(()) => eprintln!("frescod: one monitor again; renderer -> {}", renderer.name()),
                    Err(e) => eprintln!("frescod: GPU renderer not back ({e}); staying on Tier-2"),
                }
            }
            /* A span's moved monitors are not an arrangement to keep. */
            if span.is_none() {
                remember(&heads, &mut remembered, &mut mirrors_memo);
            }
            desk_reapply = desk_remote.is_some();
            screen::set(dw, dh, refresh);
            publish_outputs(&frontend, &heads, &scales, span.as_ref());
            let info = {
                let mut f = frontend.lock().unwrap();
                f.set_display_mode(dw, dh, refresh);
                f.display_info()
            };
            let _ = ev_main.send(fresco_scene_server::window::DisplayEvent::DisplayChanged {
                width: info.width, height: info.height,
                refresh_mhz: info.refresh_mhz, reserved_top: info.reserved_top,
                scale_milli: info.scale_milli,
            });
            last_gen = 0; /* repaint at once */
        }

        /* Viewed from elsewhere (viewed.rs, decision 3): the monitors
         * show the viewed screen while a session is on, and until the
         * seat is locked after it; Disconnect pressed there ends it. The
         * desktop takes the viewer's output meanwhile, as headless does,
         * and gets the monitors' back once the seat is locked. */
        if let Some(b) = split.as_deref() {
            if viewed::take_disconnect() {
                b.disconnect();
            }
            if let Some(o) = b.take_output() {
                viewer_output = o;
            }
            /* A live seat keeps the session and shows the indicator. */
            if viewed::live() && b.viewed() != viewed::live_label().is_some() {
                viewed::set_live(b.viewed());
                last_gen = 0;
            }
            if !viewed::live() {
                let on = b.viewed();
                match viewed::phase() {
                    viewed::Phase::Viewed if !on => viewed::end(),
                    p if on && p != viewed::Phase::Viewed => {
                        let first = heads.iter().find(|h| h.present);
                        let (o, w, h) = first.map_or((None, dw, dh), |h| (Some(h.output), h.mode.width, h.mode.height));
                        let sc = frontend.lock().unwrap().display_info().scale_milli;
                        viewed::begin_on(o, w, h, sc);
                        last_gen = 0;
                    }
                    _ => {}
                }
                if viewed::poll(lock::current().is_some()) {
                    last_gen = 0;
                }
            }
            /* While viewed nothing reads the desktop's frame for a monitor
             * (upload_head shows the viewed screen, direct scanout is off),
             * so its size is the viewer's alone. */
            /* Ending keeps the viewer's output until the seat is locked
             * (poll above), so nothing re-lays out to the seat before. */
            let want = match viewed::phase() {
                _ if viewed::live() => None,
                viewed::Phase::Off => None,
                viewed::Phase::Viewed => viewer_output,
                /* (None if the session ended before its output was
                 * applied: the layout may then return early, but the
                 * monitors' picture can't, fill_for covers them.) */
                viewed::Phase::Ending => desk_remote,
            };
            if want != desk_remote || (desk_reapply && want.is_some()) {
                desk_reapply = false;
                let (w, h) = want.map_or((dw, dh), |(w, h, _)| (w, h));
                renderer.resize(&vm, w, h, load_bundles).map_err(io_other)?;
                framebuffer = vec![0u8; w as usize * h as usize * 4];
                match want {
                    Some((w, h, sc)) => {
                        let mut f = frontend.lock().unwrap();
                        f.set_outputs(vec![remote_output(w, h, sc)]);
                        screen::set_outputs(f.display_outputs().outputs);
                    }
                    None => publish_outputs(&frontend, &heads, &scales, span.as_ref()),
                }
                let info = {
                    let mut f = frontend.lock().unwrap();
                    f.set_display_mode(w, h, refresh);
                    f.display_info()
                };
                screen::set(w, h, refresh);
                eprintln!("frescod: {} {w}x{h} at scale {}", if want.is_some() { "viewed; the desktop takes the viewer's output:" } else { "the desktop is the monitors' again:" }, info.scale_milli);
                let _ = ev_main.send(fresco_scene_server::window::DisplayEvent::DisplayChanged {
                    width: info.width, height: info.height,
                    refresh_mhz: info.refresh_mhz, reserved_top: info.reserved_top,
                    scale_milli: info.scale_milli,
                });
                desk_remote = want;
                last_gen = 0;
            }
        }

        let multi = heads.len() > 1;
        if span.is_some() {
            let f = comp.lock().unwrap().focus;
            if span_focus != Some(f) {
                span_focus = Some(f);
                strip_until = Some(Instant::now() + span::STRIP_SHOWN);
            }
        } else {
            (span_focus, strip_until, last_direct, direct_said) = (None, None, None, None);
        }
        let strip_end_due = strip_until.is_some_and(|t| t <= Instant::now());
        for h in &mut heads { h.observe_guard_flip(&comp); }
        let cur = redraw.current();
        let heartbeat_due = heartbeat.is_some_and(|hb| last_render.elapsed() >= hb);
        /* Video (fresco-video.md §4): the next queued frame's time, and with
         * variable refresh, when slow content must go up again so each
         * frame lasts a whole number of refreshes. */
        let now_ns = video::monotonic_ns();
        let vrr_floor = heads.iter().filter(|h| h.present && h.vrr).filter_map(|h| h.conn.vrr.map(|(lo, _)| lo * 1000)).max();
        let video_at = [
            video::VIDEOS.next_due(),
            vrr_floor.and_then(|lo| video::VIDEOS.repeat_ns(lo)).map(|r| last_present_ns + r),
        ].into_iter().flatten().min();
        let video_due = video_at.is_some_and(|t| t <= now_ns);
        /* GPU renderer: a window's raster finished since the last frame
         * (compose showed its previous drawing meanwhile). */
        renderer.pump().map_err(io_other)?;
        let raster_due = renderer.raster_landed();
        /* Hidden sprite content (the next slide) rasters a part a drawing. */
        let warming = renderer.sprites_warming();
        let warm_due = warming && last_render.elapsed() >= sprites::WARM_POLL;
        if let Some(b) = split.as_deref() {
            b.drain_pending_output_releases_with(|released| {
                renderer.release_retained_outputs(released);
            });
        }
        let blanked_now = game_mode::should_blank();
        let blank_toggled = blanked_now != was_blanked;
        let cur_resume_gen = game_mode::resume_generation();
        let resume_due = cur_resume_gen != handled_resume_gen;
        if resume_due {
            handled_resume_gen = cur_resume_gen;
        }
        let mut sleep_on_off = false;
        if blank_toggled {
            was_blanked = blanked_now;
            eprintln!("frescod: display idle blanking {}", if blanked_now { "ACTIVE" } else { "cleared" });
            if blanked_now && multi && !heads.is_empty() {
                match heads::power_off(&dpy, &mut heads) {
                    Ok(true) => {
                        eprintln!("frescod: display outputs powered off (COMMIT_OFF)");
                        last_gen = cur;
                        sleep_on_off = true;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("frescod: COMMIT_OFF failed ({e}); falling back to blank frame");
                    }
                }
            }
        }
        if (blank_toggled || resume_due) && !blanked_now && multi && heads.iter().any(|h| h.powered_off) {
            match heads::power_on(&dpy, &mut heads, renderer.can_hdr()) {
                Ok(true) => {
                    eprintln!("frescod: display outputs re-lit after wake");
                }
                Ok(false) => {
                    hotplug_pending = true;
                }
                Err(e) => {
                    eprintln!("frescod: wake re-modeset error ({e}); scheduling reconfigure");
                    for h in &mut heads {
                        h.powered_off = false;
                    }
                    hotplug_pending = true;
                }
            }
        }
        if blanked_now && (!blank_toggled || sleep_on_off) && !reset_due {
            /* Already blanked or powered off via COMMIT_OFF: absorb
             * background client damage so we do not upload black frames or
             * wake scanout while off. */
            last_gen = cur;
        }
        if cur == last_gen && (!blank_toggled || sleep_on_off) && !resume_due && !heartbeat_due && !reset_due && !video_due && !strip_end_due && !raster_due && !warm_due {
            /* Heads that missed the newest frame get it once they land. */
            let mut stale = false;
            if multi {
                let spanned = |h: &heads::Head<'_>| span.as_ref().is_some_and(|s| s.is_member(h.identity));
                for h in heads.iter_mut().filter(|h| h.present && !h.powered_off && h.stale && !spanned(h)) {
                    if h.landed() {
                        present_head(&dpy, h, None, &mut framebuffer, dw, frame_deadline_ns, &hdr_enc)?;
                    } else {
                        stale = true;
                    }
                }
                /* The span's members catch up together, once all landed. */
                let group: Vec<usize> = span
            .as_ref()
            .map(|s| s.active_heads(&heads))
            .unwrap_or_default()
            .into_iter()
            .filter(|&k| !heads[k].powered_off)
            .collect();
                if group.iter().any(|&k| heads[k].stale && !heads[k].powered_off) {
                    if group.iter().all(|&k| heads[k].landed() || heads[k].powered_off) {
                        present_span(&dpy, &mut heads, &group, last_direct.as_ref(), &mut framebuffer, dw, frame_deadline_ns, &hdr_enc)?;
                    } else {
                        stale = true;
                    }
                }
            }
            /* Nothing changed since the last present — sleep until the
             * next damage signal or explicit deadline, consuming no CPU
             * or GPU work meanwhile. */
            let mut until_beat: Option<Duration> =
                heartbeat.map(|hb| hb.saturating_sub(last_render.elapsed()));
            let clamp_wait = |cur_wait: &mut Option<Duration>, cand: Duration| {
                *cur_wait = Some(match *cur_wait {
                    Some(prev) => prev.min(cand),
                    None => cand,
                });
            };
            let now = Instant::now();
            for t in [gpu_back_at, recheck_at, span_recheck, strip_until, hotplug_pending.then(|| tracker.settles_at()).flatten()]
                .into_iter()
                .flatten()
            {
                clamp_wait(&mut until_beat, t.saturating_duration_since(now));
            }
            if stale {
                clamp_wait(&mut until_beat, STALE_POLL);
            }
            if let Some(t) = video_at {
                clamp_wait(&mut until_beat, Duration::from_nanos(t.saturating_sub(now_ns)));
            }
            if renderer.rasters_pending() {
                clamp_wait(&mut until_beat, RASTER_POLL);
            }
            if warming {
                clamp_wait(&mut until_beat, sprites::WARM_POLL.saturating_sub(last_render.elapsed()));
            }
            /* Video frames on screen once the flip carrying them lands. */
            if video::VIDEOS.awaiting() {
                match heads.iter().filter(|h| h.present && !h.powered_off).max_by_key(|h| h.mode.refresh_mhz) {
                    Some(lead) if !lead.landed() => clamp_wait(&mut until_beat, STALE_POLL),
                    _ => video::VIDEOS.landed(video::monotonic_ns(), &comp),
                }
            }
            if heads.iter().any(|h| !h.powered_off && !h.guard_frames.is_empty()) { clamp_wait(&mut until_beat, STALE_POLL); }
            if let Some(left) = next_island { clamp_wait(&mut until_beat, left); }
            if let Some(left) = game_mode::next_wake() { clamp_wait(&mut until_beat, left); }
            redraw.wait_past_opt(last_gen, until_beat);
            continue;
        }

        /* Pace on the fastest monitor: its previous frame must be on screen
         * before this one starts, both because its flip released the buffer
         * we are about to fill and because nothing presents faster than its
         * refresh. Damage that lands meanwhile coalesces into this frame. */
        let flips = |h: &heads::Head<'_>| h.present && !h.powered_off && span.as_ref().is_none_or(|s| !s.is_member(h.identity) || s.active(h.identity));
        if let Some(lead) = heads.iter().filter(|h| flips(h)).max_by_key(|h| h.mode.refresh_mhz) {
            if let Err(e) = lead.flip_done.wait(lead.frame, flip_timeout_ms()) {
                /* The reset may have taken the last flip's copy with it; the
                 * display kept its buffer, so go on and commit a fresh frame. */
                if !reset_due {
                    return Err(e);
                }
                eprintln!("frescod: frame {} did not land across the reset ({e}); presenting anew", lead.frame);
            }
        }
        for h in &mut heads { h.observe_guard_flip(&comp); }
        video::VIDEOS.landed(video::monotonic_ns(), &comp);
        if let (Some(prev_seq), Some(b)) = (active_compose_seq.take(), split.as_deref()) {
            b.end_output_compose_with(prev_seq, |released| {
                renderer.release_retained_outputs(released);
            });
        }

        /* Snapshot the generation AFTER the wait so damage during it is
         * folded into this present rather than triggering an extra one. */
        last_gen = redraw.current();
        let t_render = Instant::now();
        if strip_end_due {
            strip_until = None;
        }
        let spanned = |h: &heads::Head<'_>| span.as_ref().is_some_and(|s| s.is_member(h.identity));
        /* A span's members take the window straight when nothing covers
         * it; the desktop is composed only if some head still shows it. */
        /* Never while viewed: the viewed screen or a live seat's
         * indicator (frescod's chrome) must reach every monitor. */
        let chrome_up = strip_until.is_some() || viewed::active() || viewed::live_label().is_some();
        last_direct = match span.as_ref().map(|s| span::direct(s, &comp, split.as_deref(), &heads, chrome_up)) {
            Some(Ok(d)) => {
                if direct_said != Some("") {
                    eprintln!("frescod: span: direct scanout");
                    direct_said = Some("");
                }
                Some(d)
            }
            Some(Err(why)) => {
                if direct_said != Some(why) {
                    eprintln!("frescod: span: composed ({why})");
                    direct_said = Some(why);
                }
                None
            }
            None => None,
        };
        if reset_due {
            heads.iter_mut().for_each(|h| h.direct.clear());
        }
        // A picture is taken from a composed frame (screenshot.md §3.1).
        let compose = capture::pending() || last_direct.is_none() || heads.iter().any(|h| h.present && !h.powered_off && !spanned(h));
        let mut guards_in_frame = Vec::new();
        let mut this_compose_seq = None;
        if compose {
            let seq = next_compose_seq;
            next_compose_seq = next_compose_seq.wrapping_add(1).max(1);
            this_compose_seq = Some(seq);
            guards_in_frame = render_one_frame(&mut renderer, &frontend, &comp, split.as_deref(), dw, dh, Some(seq))
                .map_err(io_other)?;
            if animating() {
                redraw.wake(); // the next frame, once this one's flip lands
            }
            let damage = renderer.damage();
            for h in heads.iter_mut() {
                h.dirty.add(damage);
                if reset_due {
                    h.dirty.forget();
                }
            }
            if multi {
                renderer.read_pixels(&mut framebuffer).map_err(io_other)?;
            }
            capture::serve(&renderer, &comp, dw, dh);
        } else if let (Some(d), Some(s), Some(b)) = (&last_direct, &span, split.as_deref()) {
            /* Renderers still hear their sizes; pointer hits go to the
             * window, as compose would have shown it. */
            b.sync();
            let id = s.window_id as u16;
            let rect = [d.at.0, d.at.1, d.at.0 + d.px.width as i32, d.at.1 + d.px.height as i32];
            comp.lock().unwrap().shown = Some(vec![
                fresco_scene_server::window::ShownLayer { id: 0, rect: [0, 0, dw as i32, dh as i32], alpha: None },
                fresco_scene_server::window::ShownLayer { id, rect, alpha: Some(b.alpha_probe(s.window_id)) },
            ]);
        }
        // A head can keep its old image when a flip is refused or the GPU
        // is busy. Keep receipts only for heads that accepted this drawing.
        let previous: Vec<_> = heads.iter().map(|h| h.frame).collect();
        last_present_ns = video::monotonic_ns();
        for h in heads.iter_mut().filter(|h| h.present && !h.powered_off && !spanned(h)) {
            if !h.landed() {
                if !reset_due {
                    h.stale = true;
                    continue;
                }
                let _ = h.flip_done.wait(h.frame, flip_timeout_ms());
            }
            let r = if multi { None } else { Some(&mut renderer) };
            present_head(&dpy, h, r, &mut framebuffer, dw, frame_deadline_ns, &hdr_enc)?;
        }
        /* A span's members flip together: one commit, once every one of
         * them has landed its last frame (they share one clock, so they
         * land together). Members out of the span's flips are left be. */
        let group: Vec<usize> = span
            .as_ref()
            .map(|s| s.active_heads(&heads))
            .unwrap_or_default()
            .into_iter()
            .filter(|&k| !heads[k].powered_off)
            .collect();
        if !group.is_empty() {
            if group.iter().all(|&k| heads[k].landed()) || reset_due {
                for &k in &group {
                    let _ = heads[k].flip_done.wait(heads[k].frame, flip_timeout_ms());
                }
                present_span(&dpy, &mut heads, &group, last_direct.as_ref(), &mut framebuffer, dw, frame_deadline_ns, &hdr_enc)?;
            } else {
                group.iter().for_each(|&k| heads[k].stale = true);
            }
        }

        let mut flipped_any = false;
        for (h, before) in heads.iter_mut().zip(previous) {
            if h.present && h.frame != before {
                flipped_any = true;
            }
            if h.present && h.frame != before && !(spanned(h) && last_direct.is_some()) && !viewed::active() {
                h.guard_frames = guards_in_frame.iter().filter(|g| g.on(h.vp)
                    && renderer.drew_guard(u32::from(g.id), g.pixel_gen)).cloned()
                    .map(|g| (h.frame, g)).collect();
            }
        }
        if let Some(seq) = this_compose_seq {
            if flipped_any {
                active_compose_seq = Some(seq);
            } else if let Some(b) = split.as_deref() {
                b.end_output_compose_with(seq, |released| {
                    renderer.release_retained_outputs(released);
                });
            }
        }

        let cost = t_render.elapsed();
        let target_period_us = 1_000_000_000u64 / u64::from(refresh.max(1));
        let frame_interval = if animating() { last_render.elapsed() } else { cost };
        let active_pacing = animating() || video_due || raster_due || cur != last_gen;
        if active_pacing || flipped_any {
            let present_attempted = !heads.is_empty() && (compose || last_direct.is_some());
            let missed_vblank = (active_pacing && present_attempted && !flipped_any)
                || (animating()
                    && frame_interval.as_micros() as u64 > target_period_us.saturating_mul(5) / 4);
            frame_stats::record_present_timing(
                frame_interval.as_secs_f32() * 1000.0,
                target_period_us,
                missed_vblank,
                last_direct.is_some(),
            );
        }
        if let Some(base) = base_heartbeat {
            let next = base.max(cost * HEARTBEAT_COST_FACTOR);
            heartbeat = Some(next);
            if next > base && !slow_render_warned {
                slow_render_warned = true;
                eprintln!(
                    "frescod: slow renderer (frame took {cost:?}); \
                     idle heartbeat backed off to {next:?}"
                );
            }
        }

        last_render = Instant::now();
    }
}

/// The connected outputs whose monitor has an identity, as OUTPUTS shows.
fn seen_outputs(dpy: &Display) -> std::io::Result<Vec<outputs::Seen>> {
    Ok(dpy
        .outputs()?
        .out
        .iter()
        .enumerate()
        .filter(|(_, o)| o.connected() && o.identity != 0)
        .map(|(n, o)| outputs::Seen { output: n as u32, identity: o.identity })
        .collect())
}

/// A head flips only while its monitor is there.
fn mark_present(heads: &mut [heads::Head<'_>], seen: &[outputs::Seen]) {
    for h in heads.iter_mut() {
        let there = seen.iter().any(|s| s.output == h.output && s.identity == h.identity);
        if there != h.present {
            eprintln!("frescod: output {} monitor {}", h.output, if there { "back" } else { "gone; its place is kept for now" });
        }
        h.present = there;
    }
}

/// Reconfigure the heads for what the outputs show now (Tracker: settle
/// and grace). With no monitor attached at all, the desktop stays as it
/// is: the last monitor going away is not a reason to turn it off.
/// Returns whether the heads changed, and when to look again.
fn reconfigure_heads<'a>(
    cx: &heads::Ctx<'a>,
    heads: &mut Vec<heads::Head<'a>>,
    tracker: &mut outputs::Tracker,
    remembered: &HashMap<outputs::DisplaySet, outputs::Arrangement>,
    requests: &[(u32, (u32, u32, u32))],
    can_hdr: bool,
) -> std::io::Result<(bool, Option<Instant>)> {
    let seen = seen_outputs(cx.dpy)?;
    mark_present(heads, &seen);
    if seen.is_empty() {
        eprintln!("frescod: monitor unplugged; the last mode stays programmed");
        return Ok((false, None));
    }
    let layout: Vec<outputs::Seen> =
        heads.iter().map(|h| outputs::Seen { output: h.output, identity: h.identity }).collect();
    let target = tracker.target(Instant::now(), &seen, &layout);
    /* The last flips must be on screen before a mode set. */
    for h in heads.iter().filter(|h| !h.powered_off) {
        let _ = h.flip_done.wait(h.frame, flip_timeout_ms());
    }
    let changed = heads::reconfigure(cx, heads, &target.keep, requests, wanted_mode(), remembered, can_hdr)?;
    if !changed && requests.is_empty() {
        let kept: Vec<String> = heads.iter().map(|h| format!("{}x{}@{} mHz", h.mode.width, h.mode.height, h.mode.refresh_mhz)).collect();
        eprintln!("frescod: hotplug settled; the monitors are as they were ({})", kept.join(", "));
    }
    Ok((changed, target.recheck))
}

/// Remember where this set of monitors sits, and which mirror which, for
/// when it comes back. Mirrors have no place of their own.
fn remember(
    heads: &[heads::Head<'_>],
    remembered: &mut HashMap<outputs::DisplaySet, outputs::Arrangement>,
    mirrors: &mut HashMap<outputs::DisplaySet, Vec<(u64, u64)>>,
) {
    let set = outputs::display_set(heads.iter().map(|h| h.identity));
    let vps: Vec<outputs::Viewport> = heads.iter().filter(|h| h.mirror_of.is_none()).map(|h| h.vp).collect();
    let (_, arr) = outputs::remember(&vps);
    remembered.insert(set.clone(), arr);
    mirrors.insert(set, heads.iter().filter_map(|h| h.mirror_of.map(|src| (h.identity, src))).collect());
}

/// Make monitor `identity` mirror monitor `of` (0: stop). Returns the
/// re-mode it wants: a new mirror goes to its source's size if its monitor
/// offers that (a pixel for a pixel, no scaling), a former mirror back to
/// its preferred mode.
fn set_mirror(heads: &mut [heads::Head<'_>], identity: u64, of: u64) -> Result<Option<(u32, (u32, u32, u32))>, String> {
    let k = heads.iter().position(|h| h.identity == identity).ok_or("no such monitor")?;
    if of == 0 {
        if heads[k].mirror_of.take().is_none() {
            return Ok(None);
        }
        let h = &heads[k];
        eprintln!("frescod: output {} stops mirroring", h.output);
        let pref = heads::preferred_mode(&h.conn.modes).map(|i| h.conn.modes[i]);
        return Ok(pref
            .filter(|m| (m.width, m.height, m.refresh_mhz) != (h.mode.width, h.mode.height, h.mode.refresh_mhz))
            .map(|m| (h.output, (m.width, m.height, m.refresh_mhz))));
    }
    let src = heads.iter().find(|h| h.identity == of).ok_or("no such source monitor")?;
    if of == identity || src.mirror_of.is_some() || heads.iter().any(|h| h.mirror_of == Some(identity)) {
        return Err("a monitor mirrors a plain one, not itself or a mirror".into());
    }
    let (sw, sh, sr) = (src.mode.width, src.mode.height, src.mode.refresh_mhz);
    let src_out = src.output;
    let h = &mut heads[k];
    h.mirror_of = Some(of);
    let want = heads::find_mode(&h.conn.modes, Some((sw, sh, sr))).or_else(|| heads::find_mode(&h.conn.modes, Some((sw, sh, 0))));
    let remode = want
        .map(|i| h.conn.modes[i])
        .filter(|m| (m.width, m.height, m.refresh_mhz) != (h.mode.width, h.mode.height, h.mode.refresh_mhz))
        .map(|m| (h.output, (m.width, m.height, m.refresh_mhz)));
    eprintln!(
        "frescod: output {} mirrors output {}{}",
        h.output,
        src_out,
        if want.is_some() { "" } else { " (scaled to fit: its monitor has no mode of that size)" }
    );
    Ok(remode)
}

fn desktop_of(heads: &[heads::Head<'_>]) -> (u32, u32) {
    let vps: Vec<outputs::Viewport> = heads.iter().map(|h| h.vp).collect();
    outputs::desktop_size(&vps)
}

fn fastest(heads: &[heads::Head<'_>]) -> u32 {
    heads.iter().map(|h| h.mode.refresh_mhz).max().unwrap_or(0)
}

/// Put the newest desktop frame on one head and flip it. With `renderer`
/// (one head, the whole desktop), the renderer presents straight into the
/// head's scanout; otherwise the head's part of `desktop` is cropped,
/// HDR-encoded if the head is in HDR, and uploaded. A flip the display
/// refuses stops that head until the next hotplug looks again.
fn present_head(
    dpy: &Display,
    h: &mut heads::Head<'_>,
    renderer: Option<&mut Backend<'_>>,
    desktop: &mut [u8],
    desktop_w: u32,
    deadline_ns: u32,
    enc: &hdr::Encoder,
) -> std::io::Result<()> {
    let (back, next) = match upload_head(h, renderer, desktop, desktop_w, deadline_ns, enc) {
        Ok(x) => x,
        /* GPU renderer: the GPU was busy (a long raster on a shared
         * engine). Nothing was drawn into the buffer: no flip, the screen
         * keeps its frame, and the renderer asks for another pass. */
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            h.dirty.forget();
            h.stale = true;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let mut c = OutputCommit::flip(h.output, Some(h.scan.buffer(back)), true);
    c.format = h.format();
    c.in_fence = Some((&h.copy_done, next));
    c.out_fence = Some((&h.flip_done, next));
    let r = dpy.commit_multi(&[c], false)?;
    if r.failed.is_some() {
        eprintln!("frescod: flip on output {} refused (fault {}); it waits for the next hotplug", h.output, r.reason);
        h.present = false;
        return Ok(());
    }
    h.frame = next;
    h.on_screen = back;
    h.stale = false;
    Ok(())
}

/// Put the newest desktop frame into `h`'s next scanout buffer (see
/// [`present_head`]); copy_done reaches the returned frame number once it
/// is there. Returns (buffer, frame).
fn upload_head(
    h: &mut heads::Head<'_>,
    renderer: Option<&mut Backend<'_>>,
    desktop: &mut [u8],
    desktop_w: u32,
    deadline_ns: u32,
    enc: &hdr::Encoder,
) -> std::io::Result<(usize, u64)> {
    let back = (h.on_screen + 1) % h.scan.len();
    let next = h.frame + 1;
    if let Some(x) = h.direct.get_mut(back) {
        *x = None;
    }
    /* Idle blanking (game-mode.md §9.1): blank output unless KEEP_SCREEN_ON
     * lease inhibits it. */
    if game_mode::should_blank() {
        h.staging.fill(0);
        if h.hdr_on {
            enc.encode(&mut h.staging);
        }
        h.scan.upload_range(back, &h.staging, 0..h.staging.len(), deadline_ns, Some((&h.copy_done, next)))?;
        h.dirty.forget();
        return Ok((back, next));
    }
    /* Viewed from elsewhere (viewed.rs, decision 3): the monitor shows
     * frescod's viewed screen, or black, never the desktop. */
    if viewed::fill_for(h.output, h.mode.width, h.mode.height, &mut h.staging) {
        if h.hdr_on {
            enc.encode(&mut h.staging);
        }
        h.scan.upload_range(back, &h.staging, 0..h.staging.len(), deadline_ns, Some((&h.copy_done, next)))?;
        /* The buffer holds no desktop frame. */
        h.dirty.forget();
        return Ok((back, next));
    }
    /* Only the rows this buffer lacks go up. */
    let lacks = heads::Dirty::take(h, back);
    match renderer {
        Some(r) => {
            r.present(&h.scan, back, desktop, lacks, deadline_ns, (&h.copy_done, next), h.hdr_on.then_some(enc))
                .map_err(|e| if render_backend::is_busy(&*e) { std::io::Error::from_raw_os_error(libc::EBUSY) } else { io_other(e) })?
        }
        None => {
            outputs::crop_fit(desktop, desktop_w, &h.vp, &mut h.staging, h.mode.width, h.mode.height);
            if h.hdr_on {
                enc.encode(&mut h.staging);
            }
            /* Rows map one to one unless the head scales (a mirror). */
            let pitch = h.mode.width as usize * 4;
            let same = h.vp.width == h.mode.width && h.vp.height == h.mode.height;
            let range = match lacks.filter(|_| same) {
                Some(d) => {
                    let y0 = d[1].max(h.vp.y).saturating_sub(h.vp.y).min(h.mode.height);
                    let y1 = d[3].min(h.vp.y + h.vp.height).saturating_sub(h.vp.y).min(h.mode.height);
                    if y1 > y0 { y0 as usize * pitch..y1 as usize * pitch } else { 0..pitch }
                }
                None => 0..h.staging.len(),
            };
            h.scan.upload_range(back, &h.staging, range, deadline_ns, Some((&h.copy_done, next)))?;
        }
    }
    Ok((back, next))
}

/// Cut `h`'s tile out of a spanning window's drawing into its next
/// scanout buffer (direct scanout, fresco-span.md §5): only the rows that
/// changed since the drawing the buffer holds. Returns (buffer, frame).
fn upload_direct(
    h: &mut heads::Head<'_>,
    d: &span::Direct,
    deadline_ns: u32,
    enc: &hdr::Encoder,
) -> std::io::Result<(usize, u64)> {
    let back = (h.on_screen + 1) % h.scan.len();
    let next = h.frame + 1;
    if h.direct.len() != h.scan.len() {
        h.direct = vec![None; h.scan.len()];
    }
    let held = h.direct[back].filter(|&(_, hdr, vp)| hdr == h.hdr_on && vp == h.vp).map(|(g, ..)| g);
    let (mut y0, mut y1) = span::tile_rows(d, &h.vp, held).unwrap_or((0, h.mode.height));
    if y1 <= y0 {
        /* Nothing changed; one row still goes up, for the fence. */
        (y0, y1) = (0, 1.min(h.mode.height));
    }
    span::tile(d, &h.vp, &mut h.staging, (y0, y1));
    let pitch = h.mode.width as usize * 4;
    let range = y0 as usize * pitch..y1 as usize * pitch;
    if h.hdr_on {
        enc.encode(&mut h.staging[range.clone()]);
    }
    h.scan.upload_range(back, &h.staging, range, deadline_ns, Some((&h.copy_done, next)))?;
    h.direct[back] = Some((d.px.gen, h.hdr_on, h.vp));
    /* The buffer no longer holds a desktop frame. */
    h.dirty.forget();
    Ok((back, next))
}

/// Put the newest frame on a span's members (`group`: the heads in its
/// flips; the window straight with `direct`, else the desktop) and flip them in one commit, so every monitor shows the
/// same frame from the same vblank (fresco-span.md §5). A refused commit
/// is logged and tried again next frame: the members stay in the span.
fn present_span(
    dpy: &Display,
    heads: &mut [heads::Head<'_>],
    group: &[usize],
    direct: Option<&span::Direct>,
    desktop: &mut [u8],
    desktop_w: u32,
    deadline_ns: u32,
    enc: &hdr::Encoder,
) -> std::io::Result<()> {
    let mut up = Vec::with_capacity(group.len());
    for &k in group {
        up.push(match direct.filter(|_| !viewed::active() && viewed::live_label().is_none()) {
            Some(d) => upload_direct(&mut heads[k], d, deadline_ns, enc)?,
            None => upload_head(&mut heads[k], None, desktop, desktop_w, deadline_ns, enc)?,
        });
    }
    let parts: Vec<OutputCommit<'_, '_>> = group
        .iter()
        .zip(&up)
        .map(|(&k, &(back, next))| {
            let h = &heads[k];
            let mut c = OutputCommit::flip(h.output, Some(h.scan.buffer(back)), true);
            c.format = h.format();
            c.in_fence = Some((&h.copy_done, next));
            c.out_fence = Some((&h.flip_done, next));
            c
        })
        .collect();
    let refused = match dpy.commit_multi(&parts, false) {
        Ok(r) => r.failed.map(|i| format!("at output {} (fault {})", heads[group[i]].output, r.reason)),
        Err(e) => Some(e.to_string()),
    };
    drop(parts);
    if let Some(why) = refused {
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("frescod: span flip refused {why}; trying again next frame");
        }
        return Ok(());
    }
    for (&k, &(back, next)) in group.iter().zip(&up) {
        let h = &mut heads[k];
        h.frame = next;
        h.on_screen = back;
        h.stale = false;
    }
    Ok(())
}

/// What OUTPUTS shows to the span (§6): a member that dropped out leaves
/// the flips and its tile goes dark; one back (and not held out for
/// flapping) rejoins. Returns when to look again.
fn span_attach(
    s: &mut span::Span,
    dpy: &Display,
    heads: &[heads::Head<'_>],
    seen: &[outputs::Seen],
    ev: &mpsc::Sender<fresco_scene_server::window::DisplayEvent>,
    now: Instant,
) -> Option<Instant> {
    let ids: Vec<u64> = seen.iter().map(|x| x.identity).collect();
    let (changed, again) = s.attach(now, &ids);
    if changed {
        if let Err(e) = s.lock(dpy, heads) {
            eprintln!("frescod: span: flip lock after a dropout: {e}");
        }
        s.tell(ev);
    }
    again
}

/// Start a span: lay it out and move the monitors for the bezels, VRR and
/// HDR on all members or none, lock their timing, and tell the window.
#[allow(clippy::too_many_arguments)]
fn start_span<'a>(
    r: &fresco_protocol::WmSpanGroupPayload,
    cx: &heads::Ctx<'a>,
    heads: &mut Vec<heads::Head<'a>>,
    tracker: &mut outputs::Tracker,
    remembered: &HashMap<outputs::DisplaySet, outputs::Arrangement>,
    frontend: &Arc<Mutex<EnvelopeFrontend>>,
    ev: &mpsc::Sender<fresco_scene_server::window::DisplayEvent>,
    can_hdr: bool,
) -> Result<span::Span, String> {
    let mut s = span::Span::new(r, heads)?;
    tracker.spanned = s.members.clone();
    if s.vrr_mixed(heads) {
        /* One frame period for the group: fixed refresh on every member. */
        eprintln!("frescod: span: not every member has variable refresh; fixed refresh while it is up");
        s.unplace(heads);
        *span::NO_VRR.lock().unwrap() = s.members.clone();
        s.vrr_off = true;
        reconfigure_heads(cx, heads, tracker, remembered, &[], can_hdr).map_err(|e| e.to_string())?;
        s.relayout(heads)?;
    }
    s.unify_hdr(cx.dpy, heads);
    if let Err(e) = s.lock(cx.dpy, heads) {
        end_span(s, cx, heads, tracker, remembered, frontend, ev, can_hdr);
        return Err(e);
    }
    frontend.lock().unwrap().set_span_moved(s.moved());
    s.tell(ev);
    Ok(s)
}

/// End a span: the monitors back in their places, the sync group gone,
/// the members' own VRR and HDR back, and the window told.
#[allow(clippy::too_many_arguments)]
fn end_span<'a>(
    s: span::Span,
    cx: &heads::Ctx<'a>,
    heads: &mut Vec<heads::Head<'a>>,
    tracker: &mut outputs::Tracker,
    remembered: &HashMap<outputs::DisplaySet, outputs::Arrangement>,
    frontend: &Arc<Mutex<EnvelopeFrontend>>,
    ev: &mpsc::Sender<fresco_scene_server::window::DisplayEvent>,
    can_hdr: bool,
) {
    s.unplace(heads);
    span::Span::unlock(cx.dpy);
    frontend.lock().unwrap().set_span_moved(Vec::new());
    tracker.spanned.clear();
    for h in heads.iter_mut().filter(|h| s.hdr_off.contains(&h.identity)) {
        h.hdr_on = apply_hdr(cx.dpy, h.output, &h.conn, can_hdr, Some(false));
    }
    if s.vrr_off {
        span::NO_VRR.lock().unwrap().clear();
        if let Err(e) = reconfigure_heads(cx, heads, tracker, remembered, &[], can_hdr) {
            eprintln!("frescod: span: variable refresh back: {e}");
        }
    }
    s.tell_ended(ev);
    eprintln!("frescod: window {} no longer spans", s.window_id);
}

/// Tell the WM side where each monitor sits (`OP_WM_OUTPUTS`).
/// Each monitor's scale is the one the session set for it, else the
/// automatic one from its pixel density.
/// A live seat being viewed (fenestra.md §11.4): the indicator on every
/// monitor, over whatever else is there.
fn live_pills(c: &mut crate::pack::WindowFrame, px: chrome::Px) {
    let hits = match viewed::live_label() {
        Some(l) => {
            let outs: Vec<[i32; 4]> = screen::outputs().iter().map(|o| [o.rect.x, o.rect.y, o.rect.w, o.rect.h]).collect();
            chrome::viewed_pills(c, px, &outs, &l)
        }
        None => Vec::new(),
    };
    viewed::set_live_hits(hits);
}

fn publish_outputs(frontend: &Arc<Mutex<EnvelopeFrontend>>, heads: &[heads::Head<'_>], scales: &HashMap<u64, u32>, span: Option<&span::Span>) {
    let list = heads
        .iter()
        .map(|h| {
            let set = scales.get(&h.identity).copied();
            let auto = outputs::auto_scale(&h.conn.edid, h.mode.width, h.mode.height);
            let ui = set.unwrap_or_else(|| outputs::default_ui_size(h.conn.connector_type));
            fresco_protocol::WmOutput {
                output: h.output,
                identity: h.identity,
                rect: fresco_protocol::WmRect { x: h.vp.x as i32, y: h.vp.y as i32, w: h.vp.width as i32, h: h.vp.height as i32 },
                refresh_mhz: h.mode.refresh_mhz,
                present: h.present,
                scale_milli: fresco_protocol::output_scale(auto, ui),
                auto_scale_milli: auto,
                ui_size_milli: ui,
                ui_size_set: set.is_some(),
                internal: h.conn.connector_type == outputs::CONNECTOR_EDP,
                mirror_of: h.mirror_of.unwrap_or(0),
                width_mm: outputs::size_mm(&h.conn.edid).map_or(0, |s| s.0),
                height_mm: outputs::size_mm(&h.conn.edid).map_or(0, |s| s.1),
                flapping: span.is_some_and(|s| s.flapping(h.identity)),
            }
        })
        .collect();
    let mut fe = frontend.lock().unwrap();
    fe.set_outputs(list);
    screen::set_outputs(fe.display_outputs().outputs);
}

/// Move monitors on the desktop (a WM's OP_WM_ARRANGE_OUTPUTS): the named
/// ones to their new corners, shifted so the desktop starts at (0, 0). The
/// result must keep every monitor touching another with no overlap
/// (outputs::validate), else nothing changes.
fn place_outputs(heads: &mut [heads::Head<'_>], placements: &[fresco_protocol::WmOutputPlacement]) -> Result<(), String> {
    /* Mirrors have no place of their own: they follow their source. */
    let plain: Vec<usize> = (0..heads.len()).filter(|&k| heads[k].mirror_of.is_none()).collect();
    let mut at: Vec<(i64, i64)> = plain
        .iter()
        .map(|&k| {
            let h = &heads[k];
            placements
                .iter()
                .find(|p| p.identity == h.identity)
                .map_or((i64::from(h.vp.x), i64::from(h.vp.y)), |p| (i64::from(p.x), i64::from(p.y)))
        })
        .collect();
    let (mx, my) = (at.iter().map(|a| a.0).min().unwrap_or(0), at.iter().map(|a| a.1).min().unwrap_or(0));
    for a in at.iter_mut() {
        *a = (a.0 - mx, a.1 - my);
    }
    if at.iter().any(|a| a.0 > i64::from(u16::MAX) || a.1 > i64::from(u16::MAX)) {
        return Err("too far apart".into());
    }
    let vps: Vec<outputs::Viewport> = plain
        .iter()
        .zip(&at)
        .map(|(&k, a)| outputs::Viewport { x: a.0 as u32, y: a.1 as u32, ..heads[k].vp })
        .collect();
    outputs::validate(&vps)?;
    for (&k, v) in plain.iter().zip(vps) {
        heads[k].vp = v;
    }
    heads::place_mirrors(heads);
    Ok(())
}

/// Tell the WM side what output 0's monitor offers (`OP_WM_DISPLAY_MODES`):
/// a WM's mode request applies to output 0.
fn publish_output0(frontend: &Arc<Mutex<EnvelopeFrontend>>, dpy: &Display, heads: &[heads::Head<'_>]) {
    match dpy.connector_at(0) {
        Ok((conn, _)) if conn.connected => {
            let cur = heads.iter().find(|h| h.output == 0 && h.present).map(|h| h.mode_index);
            publish_modes(frontend, &conn.modes, cur);
        }
        _ => publish_modes(frontend, &[], None),
    }
}

pub(crate) fn island_idle_timeout() -> Duration {
    let secs = std::env::var("FRESCOD_ISLAND_IDLE_S").ok().and_then(|s| s.parse().ok())
        .filter(|&secs| secs > 0).unwrap_or(30 * 60);
    Duration::from_secs(secs)
}

/// Headless compositor: the same multi-window socket-server + compositing pipeline
/// as the display path, but reads the composited screen back to a PNG each frame
/// instead of scanning out. No GPU/display device needed — so the full jailed
/// desktop (forum-wm + jailed chrome) can be composited and captured anywhere.
/// `FRESCOD_HEADLESS_OUTPUTS=1280x720,1920x1080`: the headless desktop as
/// monitors side by side (for two-monitor gates: a slideshow on one, its
/// presenter view on the other). One 1280x720 monitor when unset.
fn headless_outputs() -> Vec<fresco_protocol::WmOutput> {
    let spec = std::env::var("FRESCOD_HEADLESS_OUTPUTS").unwrap_or_default();
    let mut x = 0;
    let mut out = Vec::new();
    for (i, m) in spec.split(',').enumerate() {
        let Some((w, h)) = m.trim().split_once('x').and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))) else { continue };
        if !(64..=8192).contains(&w) || !(64..=8192).contains(&h) || out.len() >= 4 {
            continue;
        }
        out.push(fresco_protocol::WmOutput {
            output: i as u32, identity: 0x4845_0000 + i as u64,
            rect: fresco_protocol::WmRect { x, y: 0, w: w as i32, h: h as i32 },
            refresh_mhz: 60_000, present: true, scale_milli: 1000, auto_scale_milli: 1000, ui_size_milli: 1000,
            ui_size_set: false, internal: i == 0, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
        });
        x += w as i32;
    }
    if out.is_empty() {
        out.push(fresco_protocol::WmOutput {
            output: 0, identity: 0x4845_0000, rect: fresco_protocol::WmRect { x: 0, y: 0, w: 1280, h: 720 },
            refresh_mhz: 60_000, present: true, scale_milli: 1000, auto_scale_milli: 1000, ui_size_milli: 1000,
            ui_size_set: false, internal: true, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
        });
    }
    out
}

/// The remote output's identity ("FEN").
const REMOTE_OUTPUT_ID: u64 = 0x4645_4e00;

/// `FRESCOD_HEADLESS_SEAT=1`: the headless outputs stand for a seat's
/// monitors (a host with monitors of its own, for gates): while viewed
/// they show the viewed screen, saved as `PNG-seat.png`.
fn headless_seat() -> bool {
    std::env::var("FRESCOD_HEADLESS_SEAT").is_ok_and(|v| v == "1")
}

/// A viewer's window or screen as the headless desktop's one output
/// (fenestra.md §4.1): `w` x `h` device pixels at its scale.
fn remote_output(w: u32, h: u32, scale_milli: u32) -> fresco_protocol::WmOutput {
    fresco_protocol::WmOutput {
        output: 0, identity: REMOTE_OUTPUT_ID, rect: fresco_protocol::WmRect { x: 0, y: 0, w: w as i32, h: h as i32 },
        refresh_mhz: 60_000, present: true, scale_milli: fresco_protocol::output_scale(scale_milli, 1000), auto_scale_milli: scale_milli,
        ui_size_milli: 1000, ui_size_set: false, internal: true, mirror_of: 0, width_mm: 0, height_mm: 0, flapping: false,
    }
}

fn run_headless(png: &str) -> std::io::Result<()> {
    let outs = headless_outputs();
    let mut W: u32 = outs.iter().map(|o| (o.rect.x + o.rect.w) as u32).max().unwrap_or(1280);
    let mut H: u32 = outs.iter().map(|o| o.rect.h as u32).max().unwrap_or(720);

    let mut renderer = Backend::from_env(W, H, None, load_bundles).map_err(io_other)?;
    eprintln!("frescod-headless: renderer {}", renderer.name());

    let cas   = Arc::new(Mutex::new(CasStore::new()));
    let scene = Arc::new(Mutex::new(SceneGraph::new()));
    let slots = Arc::new(Mutex::new(SlotTable::new()));
    let comp  = Arc::new(Mutex::new(Compositor::new_with_window0(scene, slots)));
    comp.lock().unwrap().mint_embed_tokens = true; // limen.md §5
    let (ev_tx, ev_rx) = mpsc::channel();
    comp.lock().unwrap().set_event_sink(ev_tx.clone());
    /* Synthetic input injection — the headless interactive harness. No HID device
     * needed: scripted input over a socket feeds the same event sink + hit-test as
     * real input from tactusd, so we can drive + debug the input→WM→render loop. */
    if let Ok(isock) = std::env::var("FRESCOD_INPUT_SOCK") {
        injector_reader::spawn(ev_tx.clone(), comp.clone(), W, H, isock);
    }
    /* Real input in headless mode too, when tactusd runs (VM input tests). */
    tactus_client::spawn(ev_tx.clone(), comp.clone(), tactus_client::socket(), (W, H));
    let frontend = Arc::new(Mutex::new(EnvelopeFrontend::new(cas, comp.clone())));
    frontend.lock().unwrap().set_notification_may(Some(Box::new(notify::may)));
    frontend.lock().unwrap().set_chrome_may(Some(Box::new(notify::chrome_may)));
    frontend.lock().unwrap().set_hud_may(Box::new(notify::hud_may));
    /* Headless has no connector, but clients still need an answer — the surface
     * it renders into IS the screen here. Refresh 0 says "no real mode". */
    frontend.lock().unwrap().set_display_mode(W, H, 0);
    {
        let mut fe = frontend.lock().unwrap();
        fe.set_outputs(outs.clone());
        screen::set_outputs(fe.display_outputs().outputs);
    }
    screen::set(W, H, 60_000);

    let sock = std::env::var("FRESCOD_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco/fresco.sock"));
    let wm_sock = Some(std::env::var("FRESCOD_WM_SOCK").map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco-wm/fresco-wm.sock")));
    let redraw2 = redraw::RedrawSignal::new();
    lock::watch(comp.clone(), redraw2.clone(), notify::shown);
    route::watch(redraw2.clone());
    viewed::set_redraw(redraw2.clone());
    let _ = socket_server::CHROME_PRESS.set(viewed::press_live);
    let seat = headless_seat();
    /* Video layers (fresco-video.md): composed as pixels, so only by
     * the compute renderer; with another, creating one is refused. */
    if renderer.takes_pixels() {
        let _ = fresco_scene_server::video::SINK.set(Box::new(video::Direct { redraw: redraw2.clone() }));
    }
    video::CAPTURED.store(true, std::sync::atomic::Ordering::Relaxed);
    let split = split::Broker::from_env(comp.clone(), redraw2.clone(), (W, H, 0), renderer.takes_frames(), renderer.wants_pixels());
    let subs = socket_server::spawn(
        socket_server::Shared {
            frontend: frontend.clone(),
            lane: None,
            redraw: redraw2.clone(),
            hand_off: split.as_ref().map(|b| b.hand_off()),
        },
        &sock, wm_sock.as_deref())?;
    if let Some(b) = &split {
        frontend.lock().unwrap().set_strip_pt(strip_pt_from_env());
        b.set_subs(subs.clone());
        if let Ok(p) = std::env::var("FRESCOD_CHROME_SOCK") {
            b.serve_chrome(Path::new(&p))?;
        }
        if let Some(p) = fenestra_sock() {
            b.serve_fenestra(&p, fenestra_uids()?, ev_tx.clone())?;
        }
    }
    if let Ok(p) = std::env::var("FRESCOD_GPU_SOCK") {
        gpu_app::serve(Path::new(&p))?;
    }
    let gm_sock = game_mode::default_socket_path();
    if let Err(e) = game_mode::serve(
        &gm_sock,
        Some(Box::new({
            let r = redraw2.clone();
            move || r.wake()
        })),
    ) {
        eprintln!("frescod: game-mode socket {} unavailable ({e}); continuing without KEEP_SCREEN_ON socket", gm_sock.display());
    }
    socket_server::install_embed_client(socket_server::Shared {
        frontend: frontend.clone(),
        lane: None,
        redraw: redraw2.clone(),
        hand_off: split.as_ref().map(|b| b.hand_off()),
    }, subs.clone());
    socket_server::spawn_event_fanout(ev_rx, subs, redraw2.clone(), comp.clone());
    activation::start(comp.clone());
    drag::install(comp.clone());
    eprintln!("frescod-headless: {W}x{H} on {} → {png}.png", sock.display());

    /* Damage-driven, like the display path — this loop used to render
     * + PNG-encode unconditionally at 5 Hz (encode alone costs ~1.5 s
     * under a loaded VM, and the PNG lands on the 9p share), which
     * pegged the VM whenever a jailed-desktop harness was left
     * running. Renders only when a client op or input event signals
     * damage; a long heartbeat covers unwired sources. */
    /* The capture PNG going stale between damage events is harmless
     * (it's a debug/e2e artifact), so the safety-net heartbeat is long
     * and — like the display path — scales with measured render cost:
     * a slow renderer must never turn the safety net into the load. */
    const HEADLESS_HEARTBEAT: Duration = Duration::from_secs(60);
    const HEADLESS_MIN_INTERVAL: Duration = Duration::from_millis(200);
    let out = format!("{png}.png");
    /* While an animation runs, frames go at FRESCOD_HEADLESS_HZ (60) as a
     * display's would, and are not each saved (a PNG encode costs far more
     * than a frame); the screen is saved once it ends.
     * FRESCOD_HEADLESS_EVERY_FRAME=1 saves each, numbered, to look at a
     * transition frame by frame. */
    let hz: u32 = std::env::var("FRESCOD_HEADLESS_HZ").ok().and_then(|v| v.parse().ok()).filter(|v| (1..=240).contains(v)).unwrap_or(60);
    let frame_period = Duration::from_nanos(1_000_000_000 / hz as u64);
    let every_frame = std::env::var_os("FRESCOD_HEADLESS_EVERY_FRAME").is_some();
    let mut frame_no: u64 = 0;
    let mut was_animating = false;
    let mut heartbeat = HEADLESS_HEARTBEAT;
    let mut last_gen: u64 = 0;
    let mut last_render = Instant::now()
        .checked_sub(HEADLESS_HEARTBEAT)
        .unwrap_or_else(Instant::now);
    let mut last_capture = last_render;
    let mut last_video = None;
    let mut capture_pending = false;
    let island_idle = island_idle_timeout();
    // FRESCOD_START_TRACE=1: a `start-trace` line (navigator-islands.md
    // "I5 Start trace") for each composited frame and each saved capture,
    // on CLOCK_MONOTONIC like the other hops, so the span from the player's
    // first frame to the observed pixel splits into composition and capture.
    let start_trace = std::env::var_os("FRESCOD_START_TRACE").is_some();
    let trace = |stage: &str, tag: String| if start_trace {
        eprintln!("start-trace frescod {stage} mono_us={} pid={} {tag}", video::monotonic_ns() / 1000, std::process::id());
    };
    loop {
        /* A viewer's remote output (fenestra.md §4.1): with no monitor of
         * its own, the headless desktop takes the viewer's size and scale
         * while its session is on, and its own outputs back after. A
         * host with a seat (FRESCOD_HEADLESS_SEAT=1 here: the outputs are
         * its monitors) does the same, and its monitors show the viewed
         * screen meanwhile (viewed.rs, decision 3); after the session the
         * seat is locked before they show the desktop again. With
         * FRESCOD_FENESTRA_LIVE=1 a seat keeps its own outputs. */
        let mut apply: Option<Vec<fresco_protocol::WmOutput>> = None;
        if let Some(b) = split.as_ref() {
            if viewed::take_disconnect() {
                b.disconnect();
            }
            let blank = seat && !viewed::live();
            if seat && viewed::live() && b.viewed() != viewed::live_label().is_some() {
                viewed::set_live(b.viewed());
                last_gen = 0;
            }
            if blank {
                let on = b.viewed();
                match viewed::phase() {
                    viewed::Phase::Viewed if !on => viewed::end(),
                    p if on && p != viewed::Phase::Viewed => {
                        let own = headless_outputs();
                        let sw = own.iter().map(|o| (o.rect.x + o.rect.w) as u32).max().unwrap_or(W);
                        let sh = own.iter().map(|o| o.rect.h as u32).max().unwrap_or(H);
                        viewed::begin(sw, sh, own.first().map_or(1000, |o| o.scale_milli));
                    }
                    _ => {}
                }
            }
            match b.take_output() {
                Some(Some((w, h, s))) if !(seat && viewed::live()) => apply = Some(vec![remote_output(w, h, s)]),
                Some(None) if !seat => apply = Some(headless_outputs()),
                _ => {}
            }
            if blank && viewed::poll(lock::current().is_some()) {
                apply = Some(headless_outputs());
            }
        }
        if let Some(outs) = apply {
            let remote = outs.first().is_some_and(|o| o.identity == REMOTE_OUTPUT_ID);
            let nw: u32 = outs.iter().map(|o| (o.rect.x + o.rect.w) as u32).max().unwrap_or(W);
            let nh: u32 = outs.iter().map(|o| o.rect.h as u32).max().unwrap_or(H);
            if (nw, nh) != (W, H) {
                renderer.resize_headless(nw, nh, load_bundles).map_err(io_other)?;
                (W, H) = (nw, nh);
            }
            let info = {
                let mut fe = frontend.lock().unwrap();
                fe.set_outputs(outs);
                screen::set_outputs(fe.display_outputs().outputs);
                fe.set_display_mode(W, H, 0);
                fe.display_info()
            };
            screen::set(W, H, 60_000);
            eprintln!("frescod-headless: {} {W}x{H} at scale {}", if remote { "the viewer's output:" } else { "own outputs again:" }, info.scale_milli);
            let _ = ev_tx.send(fresco_scene_server::window::DisplayEvent::DisplayChanged {
                width: info.width, height: info.height,
                refresh_mhz: info.refresh_mhz, reserved_top: info.reserved_top,
                scale_milli: info.scale_milli,
            });
            last_gen = 0; /* repaint at once */
        }
        let next_island = socket_server::retire_idle_islands(&comp, island_idle);
        let cur = redraw2.current();
        let heartbeat_due = last_render.elapsed() >= heartbeat;
        let (now_ns, video_at) = (video::monotonic_ns(), video::VIDEOS.next_due());
        if video_at.is_some() { last_video = Some(Instant::now()); }
        // Between two incoming frames the queue can be empty. A scene update
        // in that gap must not put the video compositor to sleep for 200 ms.
        let video_active = last_video.is_some_and(|t| t.elapsed() < HEADLESS_MIN_INTERVAL);
        let capture_wait = HEADLESS_MIN_INTERVAL.saturating_sub(last_capture.elapsed());
        if let Some(b) = split.as_deref() {
            b.drain_pending_output_releases_with(|released| {
                renderer.release_retained_outputs(released);
            });
        }
        if cur == last_gen && !heartbeat_due && !video_at.is_some_and(|t| t <= now_ns)
            && !(capture_pending && capture_wait.is_zero()) {
            let mut until_beat = heartbeat.saturating_sub(last_render.elapsed());
            if capture_pending { until_beat = until_beat.min(capture_wait); }
            if let Some(t) = video_at {
                until_beat = until_beat.min(Duration::from_nanos(t.saturating_sub(now_ns)));
            }
            if let Some(left) = next_island { until_beat = until_beat.min(left); }
            redraw2.wait_past(last_gen, until_beat);
            continue;
        }
        /* Coalesce bursts: floor the interval between captures (a frame
         * period while animating). */
        let floor = if was_animating || video_active { frame_period } else { HEADLESS_MIN_INTERVAL };
        let since = last_render.elapsed();
        if since < floor {
            std::thread::sleep(floor - since);
        }

        last_gen = redraw2.current();
        let t_render = Instant::now();
        trace("frame-begin", format!("gen={last_gen} slept_ms={}", floor.saturating_sub(since).as_millis()));
        let headless_compose_seq = frame_no + 1;
        let guards = render_one_frame(&mut renderer, &frontend, &comp, split.as_deref(), W, H, Some(headless_compose_seq)).map_err(io_other)?;
        trace("composited", format!("frame={}", frame_no + 1));
        capture::serve(&renderer, &comp, W, H);
        /* No flip here: on screen once captured. */
        video::VIDEOS.landed(video::monotonic_ns(), &comp);
        if let Some(b) = split.as_deref() {
            b.end_output_compose_with(headless_compose_seq, |released| {
                renderer.release_retained_outputs(released);
            });
        }
        frame_no += 1;
        let cost = t_render.elapsed();
        let frame_interval = if was_animating || video_active { last_render.elapsed() } else { cost };
        frame_stats::record_present_timing(
            frame_interval.as_secs_f32() * 1000.0,
            16_667,
            false,
            false,
        );
        let now_animating = animating();
        if now_animating {
            redraw2.wake();
        }
        // A video landing is clocked like a display frame. PNG captures keep
        // their own slower cadence. Wake once for a final skipped capture.
        let saving = every_frame || (!now_animating && (!video_active || last_capture.elapsed() >= HEADLESS_MIN_INTERVAL));
        capture_pending = !now_animating && !saving;
        was_animating = now_animating;
        if !saving {
            last_render = Instant::now();
            continue;
        }
        let out = if every_frame && now_animating { format!("{png}-{frame_no:06}.png") } else { out.clone() };
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        renderer.read_pixels(&mut rgba).map_err(io_other)?;
        for px in rgba.chunks_exact_mut(4) { px.swap(0, 2); } // BGRA → RGBA
        /* The seat's monitors: the viewed screen, or the desktop. */
        if seat {
            /* While viewed: the viewed screen, or black, never the desktop. */
            let (sw, sh, px) = match viewed::picture() {
                Some((w, h, mut px)) => {
                    for p in px.chunks_exact_mut(4) { p.swap(0, 2); }
                    (w, h, px)
                }
                None if viewed::active() => (W, H, [0, 0, 0, 255].repeat((W * H) as usize)),
                None => (W, H, rgba.clone()),
            };
            if let Some(img) = image::RgbaImage::from_raw(sw, sh, px) {
                let (seat_out, tmp) = (format!("{png}-seat.png"), format!("{png}-seat.png.new"));
                if img.save_with_format(&tmp, image::ImageFormat::Png).is_ok() {
                    let _ = std::fs::rename(&tmp, &seat_out);
                }
            }
        }
        if let Some(img) = image::RgbaImage::from_raw(W, H, rgba) {
            let tmp = format!("{out}.new");
            if img.save_with_format(&tmp, image::ImageFormat::Png).is_ok() {
                if std::fs::rename(&tmp, &out).is_ok() && !viewed::active() {
                    for guard in guards {
                        guard.landed(&comp, activation::now_ns());
                    }
                }
                trace("png-saved", format!("frame={frame_no}"));
            }
        }
        last_capture = Instant::now();
        heartbeat = HEADLESS_HEARTBEAT.max(t_render.elapsed() * 8);
        last_render = Instant::now();
    }
}

/// Snapshot the current per-window scene states, one [`WindowFrame`] per
/// visible window bottom to top, each in its own coordinates, and render
/// the screen with the selected backend. The compute and gpu backends draw
/// each window into its own surface and compose them (threat model
/// §2.5.2); Vulkan merges them into one scene.
/// A declarative animation ran in the frame just drawn: draw the next.
static ANIMATING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Until when (monotonic ns) a split renderer said an animation runs in
/// the frame it sent: frescod composes at the display's rate until then.
static SPLIT_ANIMATING_UNTIL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A split renderer's frame came with an animation running.
pub(crate) fn split_animating_for(d: Duration) {
    let until = video::monotonic_ns().saturating_add(d.as_nanos() as u64);
    SPLIT_ANIMATING_UNTIL.fetch_max(until, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn animating() -> bool {
    ANIMATING.load(std::sync::atomic::Ordering::Relaxed)
        || video::monotonic_ns() < SPLIT_ANIMATING_UNTIL.load(std::sync::atomic::Ordering::Relaxed)
}

/// `FRESCOD_FENESTRA_SOCK`, where fenestrad's link is served: None when
/// unset, or when its directory does not exist (remote viewing was not
/// commissioned on this host: `scripts/fenestra-service.sh` makes it), said
/// in the log. Any other failure to serve it stops frescod.
pub(crate) fn fenestra_sock() -> Option<std::path::PathBuf> {
    let p = std::path::PathBuf::from(std::env::var_os("FRESCOD_FENESTRA_SOCK")?);
    match p.parent().filter(|d| !d.as_os_str().is_empty()) {
        Some(d) if !d.is_dir() => {
            eprintln!("frescod: no {}: remote viewing is not set up here, no fenestra link", d.display());
            None
        }
        _ => Some(p),
    }
}

/// Only the launcher-resolved Fenestra account may hold the service link.
/// Standalone deployments select peer UIDs with FRESCOD_FENESTRA_UIDS.
pub(crate) fn fenestra_uids() -> std::io::Result<Vec<u32>> {
    if let Some(ids) = activation::launcher_peers() {
        return Ok(ids.get("_fenestra").copied().into_iter().collect());
    }
    match std::env::var("FRESCOD_FENESTRA_UIDS") {
        Err(_) => Ok(vec![0]),
        Ok(v) => v
            .split(',')
            .map(|w| w.trim().parse::<u32>().map_err(|_| std::io::Error::other(format!("FRESCOD_FENESTRA_UIDS: {w:?} is not a uid"))))
            .collect(),
    }
}

/// The last whole frame of each window drawn from the live scene (single-process
/// mode), by window id, with its owner: an id used again by another client
/// never shows the first one's.
#[derive(Default)]
struct WholeFrames(HashMap<u32, (u32, u32, WindowFrame)>);

impl WholeFrames {
    /// What to draw for `id` now. Between a client's FRAME_BEGIN and FRAME_END
    /// its old scene is cleared and its new one incomplete, so the window keeps
    /// its last whole frame, or is left out if it has none. Nothing waits: a
    /// client that never ends its frame holds up only its own window.
    fn pick(&mut self, id: u32, owner: (u32, u32), in_frame: bool, packed: impl FnOnce() -> Option<WindowFrame>) -> Option<WindowFrame> {
        if in_frame {
            return self.0.get(&id).filter(|(c, u, _)| (*c, *u) == owner).map(|(.., w)| w.clone());
        }
        let w = packed();
        match &w {
            Some(w) => drop(self.0.insert(id, (owner.0, owner.1, w.clone()))),
            None => drop(self.0.remove(&id)),
        }
        w
    }

    /// Windows that are gone or hidden keep nothing.
    fn retain(&mut self, shown: &[u32]) {
        self.0.retain(|id, _| shown.contains(id));
    }
}

static WHOLE_FRAMES: std::sync::LazyLock<Mutex<WholeFrames>> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
mod whole_frame_tests {
    use super::*;

    fn at(w: u32) -> Option<WindowFrame> {
        Some(WindowFrame { id: 1, size: (w, 1), ..Default::default() })
    }
    fn width(w: Option<WindowFrame>) -> Option<u32> {
        w.map(|w| w.size.0)
    }

    #[test]
    fn a_window_in_mid_frame_keeps_its_last_and_holds_up_no_other() {
        let mut f = WholeFrames::default();
        let never = || -> Option<WindowFrame> { panic!("half a frame was packed") };
        // Window 2 opens a frame before it ever ended one, and never ends it.
        assert_eq!(width(f.pick(2, (2, 60), true, never)), None);
        for n in 1..=50 {
            assert_eq!(width(f.pick(1, (1, 50), false, || at(n))), Some(n), "the other window's every frame is drawn");
            assert_eq!(width(f.pick(2, (2, 60), true, never)), None);
        }
        assert_eq!(width(f.pick(1, (1, 50), true, never)), Some(50));
        assert_eq!(width(f.pick(1, (1, 50), true, never)), Some(50), "again, as long as it takes");
        // The id is another client's, or another uid's, now.
        assert_eq!(width(f.pick(1, (3, 50), true, never)), None);
        assert_eq!(width(f.pick(1, (1, 51), true, never)), None);
        f.retain(&[2]);
        assert_eq!(width(f.pick(1, (1, 50), true, never)), None, "a window that went away keeps nothing");
    }
}

pub(crate) fn render_one_frame(
    renderer: &mut Backend<'_>,
    frontend: &Arc<Mutex<EnvelopeFrontend>>,
    comp:     &Arc<Mutex<Compositor>>,
    split:    Option<&split::Broker>,
    screen_w: u32, screen_h: u32,
    compose_seq: Option<u64>,
) -> Result<Vec<GuardFrame>, Box<dyn std::error::Error>> {
    /* Toasts above every window, inside their band (tabula.md §5),
     * whatever the WM or the client asked; before sync, which passes
     * the sizes on to renderers. */
    let top = frontend.lock().unwrap().reserved_top();
    {
        let band = fresco_protocol::notification_band(screen_w, screen_h, top);
        comp.lock().unwrap().clamp_notifications(band);
    }
    if let Some(b) = split {
        b.sync();
    }
    /* Snapshot WM state to (id, pos, size), in z-order bottom→top. The
     * implicit screen window (id 0) is the whole screen; a content
     * window with no size yet gets the screen's, as before surfaces. */
    let full = (screen_w as f32, screen_h as f32);
    /* The lock screen (lock-screen.md §3): while the seat is locked only
     * its windows and Sigillum's sheets are in the z-order. */
    let lock = lock::current();
    /* Read for every frame: an old answer could show one person's
     * notification to another, or hide the first one of a new shelf. */
    let notifiers = notify::shown(&lock::seat_path());
    let seat = lock::seat_of(&lock::seat_path());
    let layers: Vec<(u32, (f32, f32), (f32, f32))> = {
        let mut g = comp.lock().unwrap();
        g.set_lock(lock);
        g.set_seat(seat);
        g.set_notifiers(notifiers);
        let mut out = Vec::with_capacity(g.windows.len());
        /* Window 0 first (the WM's background scene), except while
         * locked: the screen behind the lock is blank. */
        if !g.locked() {
            out.push((0u32, (0.0, 0.0), full));
        }
        for &id in &g.z_order {
            if id == 0 { continue; }
            if let Some(w) = g.windows.get(&id) {
                /* Skip surfaces the WM gated (OP_WM_SET_RENDERING): a
                 * fully-occluded surface contributes nothing, so don't
                 * compose it — its GPU work for this frame is elided. */
                if !w.rendering { continue; }
                let size = if w.size.0 >= 1.0 && w.size.1 >= 1.0 { w.size } else { full };
                out.push((id as u32, (w.pos.0, w.pos.1), size));
            }
        }
        out
    };

    let guards: HashMap<u32, _> = comp.lock().unwrap().windows.iter()
        .filter(|(_, w)| w.guard.is_some() && w.embed_token != [0; 16])
        .map(|(&id, w)| (u32::from(id), (w.embed_token, w.presented))).collect();
    let mut guards_in_frame = Vec::new();
    let mut windows: Vec<WindowFrame> = Vec::with_capacity(layers.len());
    /* The compute backend draws animated groups as sprites (sprites.rs). */
    let promote = renderer.takes_pixels();
    /* Clients' socket threads wait on this lock to apply their ops, so
     * how long packing holds it is how long frescod stops reading them. */
    let owners: HashMap<u32, (u32, u32)> = comp.lock().unwrap().windows.iter()
        .map(|(&id, w)| (u32::from(id), (w.owner, w.owner_uid))).collect();
    let mut whole = WHOLE_FRAMES.lock().unwrap();
    whole.retain(&layers.iter().map(|(id, ..)| *id).collect::<Vec<_>>());
    let t_pack = Instant::now();
    {
        let mut fe = frontend.lock().unwrap();
        /* Declarative animations (pergola.md §4.2) to this frame's time:
         * while any runs, the loop draws again at the next frame. */
        let now = video::monotonic_ns();
        fenrec::tick(now);
        let live = fe.tick_animations(now);
        ANIMATING.store(live, std::sync::atomic::Ordering::Relaxed);
        let fe = &*fe;
        for (win_id, pos, size) in &layers {
            /* A window a renderer draws (split mode) comes as its last
             * checked frame, at the size the broker gave it. */
            let drawing = if let Some((commit, mut w)) = split.and_then(|b| b.drawing(*win_id)) {
                w.pos = *pos;
                Some((commit, w))
            } else {
                let in_frame = fe.window_state(*win_id).is_some_and(|s| s.in_frame);
                let commit = fe.window_state(*win_id).filter(|s| !s.in_frame && s.track_presentation).map_or(0, |s| s.committed_frames);
                let w = whole.pick(*win_id, owners.get(win_id).copied().unwrap_or_default(), in_frame, || if promote {
                    pack::window_frame_promoted(fe, *win_id, *pos, *size, &renderer.sprite_keep(*win_id))
                } else {
                    pack::window_frame(fe, *win_id, *pos, *size)
                });
                w.map(|mut w| { w.pos = *pos; (commit, w) })
            };
            if let Some((commit, w)) = drawing {
                if let Some(&(token, presented)) = guards.get(win_id) {
                    if presented.needs(commit) {
                        let (width, height) = render_backend::surface_size(&w);
                        let (x, y) = (w.pos.0.round() as i32, w.pos.1.round() as i32);
                        guards_in_frame.push(GuardFrame {
                            id: u16::try_from(*win_id)?, token, commit, pixel_gen: w.pixels.as_ref().map(|p| p.gen),
                            rect: [x, y, x.saturating_add(width as i32), y.saturating_add(height as i32)],
                        });
                    }
                }
                windows.push(w);
            }
        }
    }

    let held = t_pack.elapsed();
    if std::env::var_os("FRESCOD_RENDER_TIMES").is_some() {
        eprintln!("frescod: snapshot {:.1} ms ({} windows)", held.as_secs_f64() * 1e3, windows.len());
    }
    let ((uploads, clears), passed_over) = {
        let mut fe = frontend.lock().unwrap();
        fenrec::draw();
        (fe.take_pending_uploads(), fe.updates_passed_over())
    };
    if held >= Duration::from_millis(20) {
        let ops: usize = windows.iter().map(|w| w.rects.len() + w.paths.len() + w.fills.len() + w.run_ids.iter().map(|r| r.len()).sum::<usize>()).sum();
        eprintln!("frescod: packing held the scene lock {} ms ({} windows, {} nodes); clients' ops waited", held.as_millis(), windows.len(), ops);
    }
    /* What compose puts on screen, for pointer hit-testing (F4c): each
     * window at its rounded position, at its surface's size. */
    let mut rects: Vec<(u32, [i32; 4])> = windows.iter().map(|w| {
        let (x, y) = (w.pos.0.round() as i32, w.pos.1.round() as i32);
        let (sw, sh) = render_backend::surface_size(w);
        (w.id, [x, y, x.saturating_add(sw as i32), y.saturating_add(sh as i32)])
    }).collect();
    /* frescod's chrome is in points, at the scale of the monitor at the
     * desktop's origin (resolution-independence.md §8). */
    let px = chrome::Px::new(comp.lock().unwrap().new_scale_milli);
    /* Sheets (scrinium.md §4.4): the parent dimmed by a layer just under
     * the sheet (after the hit-test rects: the compositor holds the
     * parent's input itself), and framed and tagged in the chrome below. */
    let sheets: Vec<chrome::Sheet> = {
        let c = comp.lock().unwrap();
        let found: Vec<(u32, u32, u32)> = rects.iter().filter_map(|&(id, _)| {
            let w = u16::try_from(id).ok()?;
            if !c.is_sheet(w) {
                return None;
            }
            let win = c.windows.get(&w)?;
            Some((id, win.slot?.parent as u32, win.owner_uid))
        }).collect();
        drop(c);
        let mut out = Vec::new();
        for (sheet, parent, uid) in found {
            let (Some(&(_, sr)), Some(&(_, pr))) = (rects.iter().find(|(l, _)| *l == sheet), rects.iter().find(|(l, _)| *l == parent)) else { continue };
            if let Some(at) = windows.iter().position(|w| w.id == sheet) {
                windows.insert(at, chrome::dim_layer(chrome::dim_id(sheet), pr));
            }
            out.push(chrome::Sheet { rect: sr, app: chrome::app_label(uid), dev: false, debugging: false, persona: None });
        }
        /* Dev builds (homes.md §5.3): every window of one framed in amber
         * and tagged with the workspace it came from. */
        let owners: Vec<(u32, u32)> = {
            let c = comp.lock().unwrap();
            rects.iter().filter_map(|&(id, _)| Some((id, c.windows.get(&u16::try_from(id).ok()?)?.owner_uid))).collect()
        };
        for (id, uid) in owners {
            let app = chrome::app_label(uid);
            let Some(&(_, r)) = rects.iter().find(|(l, _)| *l == id) else { continue };
            if app.starts_with("dev.") {
                let debugging = chrome::debugging(&app);
                out.push(chrome::Sheet { rect: r, app, dev: true, debugging, persona: None });
            } else if let Some((name, colour)) = chrome::persona_of(uid) {
                /* A named persona's window (personas.md §7): framed in its
                 * colour and tagged with its name, from the registry; with
                 * its VPN's route (vpn.md §7.4), amber when that is down. */
                let (tag, colour) = match route::route(chrome::person_of(uid).as_deref(), Some(&name)) {
                    Some(r) => (r.label(&name), if r.warns() { route::DOWN_COLOUR } else { colour }),
                    None => (name, colour),
                };
                out.push(chrome::Sheet { rect: r, app: tag, dev: false, debugging: false, persona: Some(colour) });
            }
        }
        out
    };
    /* Credential slots (arca-autofill.md §4): what this frame shows of
     * each, before frescod's own chrome goes on top. */
    let slots = credential::observe_frame(comp, &rects, [0, top as i32, screen_w as i32, screen_h as i32], activation::now_ns());
    /* Islands (navigator-ui.md §6.3): framed and tagged on top, dashed
     * while anything composed above overlaps them (they then take no
     * input: Compositor::pointer_target). */
    let island_ids: Vec<u32> = {
        let c = comp.lock().unwrap();
        rects.iter().map(|&(id, _)| id).filter(|&id| u16::try_from(id).is_ok_and(|w| c.is_island(w))).collect()
    };
    let island_at = |id: u32, origin: Option<String>| -> Option<chrome::Island> {
        let at = rects.iter().position(|(l, _)| *l == id)?;
        let r = rects[at].1;
        let covers = rects[at + 1..].iter().map(|(_, rect)| *rect).collect();
        let covered = comp.lock().unwrap().island_covered_in(rects.iter().map(|&(l, r)| (l as u16, r)), id as u16);
        let can_stop = comp.lock().unwrap().windows.get(&(id as u16)).is_some_and(|w| w.island_stop.is_some());
        Some(chrome::Island { rect: r, covered, covers, can_stop, origin })
    };
    /* Trusted chrome (F4d), split mode: frescod's own layer, on top. */
    if let Some(b) = split {
        /* The focus read and released first: origin() takes the broker's
         * window locks, which a renderer's thread takes before comp. */
        let (focus, covers, hosted, focus_parent, focus_uid) = {
            let c = comp.lock().unwrap();
            /* The strip follows the page (navigator-ui.md §6.1): a focused
             * slot child with no origin of its own (a Limen child, the
             * Navigator's page) is named by the window it is bound into. */
            let focus_parent = c.focus.and_then(|f| c.windows.get(&(f as u16))).and_then(|w| w.slot.map(|s| s.parent));
            let focus_uid = c.focus.and_then(|f| c.windows.get(&(f as u16)))
                .filter(|w| !matches!(w.role, fresco_protocol::WmRole::Chrome | fresco_protocol::WmRole::Background))
                .map(|w| w.owner_uid);
            /* Panels apps hang from the bar by its grant: a label over
             * each names the app (forum-status-items.md §4). */
            let hosted: Vec<([i32; 4], String, bool)> = rects.iter()
                .filter_map(|&(id, r)| {
                    let w = c.windows.get(&u16::try_from(id).ok()?)?;
                    let p = w.popup.filter(|p| p.hosted.is_some())?;
                    let below = p.told.map_or(p.side, |t| t.4) != fresco_protocol::popup_side::ABOVE;
                    Some((r, chrome::app_label(w.owner_uid), below))
                })
                .collect();
            /* The shell's own windows (the bar, its menus, notifications)
             * stack above every app: the focus ring goes under them. */
            let covers: Vec<[i32; 4]> = rects.iter()
                .filter(|(id, _)| Some(*id as u16) != c.focus.map(|f| f as u16) && u16::try_from(*id).is_ok_and(|w| c.shell_layer(w)))
                .map(|&(_, r)| r)
                .collect();
            (c.focus, covers, hosted, focus_parent, focus_uid)
        };
        let unified_bar = chrome::has_unified_bar(px, screen_w, &covers);
        let focus_app = unified_bar.then_some(()).and(focus_uid).and_then(chrome::registered_app);
        let origin = |id: u16| {
            b.origin(id)
                .or_else(|| focus_parent.filter(|_| focus.map(|f| f as u16) == Some(id)).and_then(|p| b.origin(p)))
                .or_else(|| focus_app.clone().filter(|_| focus.map(|f| f as u16) == Some(id)))
        };
        let islands: Vec<chrome::Island> = island_ids.iter().filter_map(|&id| island_at(id, u16::try_from(id).ok().and_then(|w| b.origin(w)))).collect();
        let note = focus.and_then(|f| activation::strip_note(u32::from(f)));
        /* The persona chip (personas.md §7): the focused window's named
         * persona, from the registry by its owner (a slot child's own, else
         * the window it is bound into); "personal" while any other window
         * on screen is a named persona's, so both sides are labelled. */
        let chip: Option<(String, [u8; 3])> = {
            let c = comp.lock().unwrap();
            let owner = |id: u16| c.windows.get(&id).map(|w| w.owner_uid);
            let named = |u: u32| chrome::persona_of(u).map(|p| (u, p));
            let mine = focus.and_then(|f| owner(f as u16)).and_then(named)
                .or_else(|| focus_parent.and_then(owner).and_then(named));
            /* With the route (vpn.md §7.4): `work - via acme`, amber when
             * the persona's VPN is down. */
            let with_route = |name: String, colour: [u8; 3], r: Option<route::Route>| match r {
                Some(r) => (r.label(&name), if r.warns() { route::DOWN_COLOUR } else { colour }),
                None => (name, colour),
            };
            match mine {
                Some((u, (name, colour))) => {
                    let r = route::route(chrome::person_of(u).as_deref(), Some(&name));
                    Some(with_route(name, colour, r))
                }
                None => {
                    let any = rects.iter().any(|&(id, _)| u16::try_from(id).ok().and_then(owner).is_some_and(|u| chrome::persona_of(u).is_some()));
                    ((any || route::any_vpn()) && focus.is_some())
                        .then(|| with_route("personal".to_string(), [0x9c, 0xa3, 0xaf], route::route(None, None)))
                }
            }
        };
        let mut c = chrome::build_with(px, screen_w, focus, origin, note.as_deref(), &rects, &slots, &covers, &hosted, &islands, chip.as_ref().map(|(n, c)| (n.as_str(), *c)));
        let top_edge = if chrome::has_unified_bar(px, screen_w, &covers) {
            px.p(chrome::UNIFIED_BAR_PT as i32)
        } else {
            px.strip()
        };
        chrome::sheet_frames(&mut c, px, &sheets, top_edge, (screen_w as i32, screen_h as i32));
        live_pills(&mut c, px);
        c.size = (c.size.0.min(screen_w), c.size.1.min(screen_h));
        b.send_chrome(&c);
        rects.push((c.id, [0, 0, c.size.0 as i32, c.size.1 as i32]));
        windows.push(c);
    } else if let Some(mut c) = chrome::slot_frames(px, &slots, &island_ids.iter().filter_map(|&id| island_at(id, None)).collect::<Vec<_>>())
        .or_else(|| (!sheets.is_empty() || viewed::live_label().is_some()).then(|| crate::pack::WindowFrame { id: chrome::CHROME_ID, pos: (0.0, 0.0), size: (1, 1), ..Default::default() }))
    {
        /* Direct mode: no strip, but slots, sheets and a live seat's
         * indicator still get their frame. */
        chrome::sheet_frames(&mut c, px, &sheets, 0, (screen_w as i32, screen_h as i32));
        live_pills(&mut c, px);
        c.size = (c.size.0.min(screen_w), c.size.1.min(screen_h));
        rects.push((c.id, [0, 0, c.size.0 as i32, c.size.1 as i32]));
        windows.push(c);
    }
    /* Video layers (fresco-video.md §3): each the latest frame due, just
     * under its window, clipped to it; a window answers clicks inside its
     * layers itself (they are part of it, §10). */
    let mut video_rects: std::collections::HashMap<u32, Vec<[i32; 4]>> = std::collections::HashMap::new();
    let (mut protected_shown, mut video_of) = (Vec::new(), Vec::new());
    if renderer.takes_pixels() {
        let composed: std::collections::HashSet<u32> = windows.iter().map(|w| w.id).collect();
        let mut due = video::VIDEOS.take(video::monotonic_ns(), &composed);
        if !due.is_empty() {
            let mut out = Vec::with_capacity(windows.len() + due.len());
            for w in windows.drain(..) {
                let (ww, wh) = render_backend::surface_size(&w);
                for v in due.remove(&w.id).unwrap_or_default() {
                    let Some((mut px, at)) = video::clip(&v.pixels, v.at, ww, wh) else { continue };
                    /* Protected (fresco-video.md §6): black in a capture. */
                    if v.protected && video::CAPTURED.load(std::sync::atomic::Ordering::Relaxed) {
                        px = video::pixels(px.width, px.height, vec![0xff00_0000; px.px.len()], px.seq);
                    }
                    video_rects.entry(w.id).or_default().push([at.0, at.1, at.0 + px.width as i32, at.1 + px.height as i32]);
                    /* For pictures (screenshot.md §3.1): which window the
                     * layer is part of, and where protected video shows. */
                    video_of.push((v.id, w.id));
                    if v.protected {
                        let (x, y) = (w.pos.0.round() as i32 + at.0, w.pos.1.round() as i32 + at.1);
                        protected_shown.push((w.id, [x, y, x + px.width as i32, y + px.height as i32]));
                    }
                    out.push(WindowFrame {
                        id: v.id,
                        pos: (w.pos.0.round() + at.0 as f32, w.pos.1.round() + at.1 as f32),
                        size: (px.width, px.height),
                        pixels: Some(px),
                        ..Default::default()
                    });
                }
                out.push(w);
            }
            windows = out;
        }
    }
    /* A window drawn as pixels (split pixel mode) answers from them. */
    let drawn: std::collections::HashSet<u32> =
        windows.iter().filter(|w| w.pixels.is_some()).map(|w| w.id).collect();
    let owners: HashMap<u32, u32> = {
        let c = comp.lock().unwrap();
        frame_stats::frame(passed_over, windows.iter().filter(|w| w.id != 0).map(|w| {
            let key = match (&w.pixels, split.and_then(|b| b.frame(w.id))) {
                (Some(p), _) => p.gen,
                (None, Some(f)) => Arc::as_ptr(&f) as u64,
                (None, None) => 0,
            };
            let title = u16::try_from(w.id).ok().and_then(|id| c.windows.get(&id)).map(|w| w.title.clone()).unwrap_or_default();
            (w.id, key, title)
        }));
        windows
            .iter()
            .filter(|w| w.id != 0)
            .filter_map(|w| {
                let id = u16::try_from(w.id).ok()?;
                let win = c.windows.get(&id)?;
                let uid = crate::socket_server::client_uid(win.owner).unwrap_or(win.owner_uid);
                Some((w.id, uid))
            })
            .collect()
    };
    renderer.set_window_owners(owners);
    if let (Some(b), Some(seq)) = (split, compose_seq) {
        let win_ids: Vec<u32> = windows.iter().map(|w| w.id).collect();
        let pinned = b.begin_output_compose(&win_ids, seq);
        renderer.sync_retained_outputs(&pinned, |w, oid| b.clone_output_fd(w, oid));
    }
    capture::note_frame(protected_shown, video_of);
    renderer.render(ScreenInput { windows, uploads, clears })?;
    /* Fills packed here that did not draw: their owners hear which. */
    /* A window's frame too costly to raster on the GPU (H6): its owner is
     * told; in split mode the broker passes it to the window's renderer. */
    for (id, cost, limit) in renderer.take_raster_refusals() {
        guards_in_frame.retain(|g| u32::from(g.id) != id);
        comp.lock().unwrap().emit(fresco_scene_server::window::DisplayEvent::BudgetRefused {
            window_id: id, resource: fresco_protocol::budget::RASTER_TIME, id: 0, used: cost, limit,
        });
    }
    let drops = renderer.take_fill_drops();
    if !drops.is_empty() {
        let mut c = comp.lock().unwrap();
        for (id, d) in drops {
            if !d.is_empty() { guards_in_frame.retain(|g| u32::from(g.id) != id); }
            if let Ok(id) = u16::try_from(id) {
                c.set_fill_drops(id, d);
            }
        }
    }
    /* Each layer's alpha comes from the frame it was drawn from, so a
     * pixel a window left transparent passes the click on (F4c′). */
    let frames: std::collections::HashMap<u32, Arc<fresco_compute::Frame>> =
        renderer.frames().iter().cloned().collect();
    let shown = rects.into_iter().map(|(id, rect)| {
        let alpha = if let (true, Some(b)) = (drawn.contains(&id), split) {
            Some(b.alpha_probe(id))
        } else {
            frames.get(&id).cloned().map(|f| -> fresco_scene_server::window::AlphaProbe {
                Arc::new(move |x, y| fresco_compute::reference::alpha_at(&f, x, y))
            })
        };
        let alpha = match (alpha, video_rects.remove(&id)) {
            (Some(a), Some(vr)) => Some(Arc::new(move |x: u32, y: u32| {
                let (x, y) = (x as i32, y as i32);
                if vr.iter().any(|r| x >= r[0] && y >= r[1] && x < r[2] && y < r[3]) { 255 } else { a(x as u32, y as u32) }
            }) as fresco_scene_server::window::AlphaProbe),
            (a, _) => a,
        };
        fresco_scene_server::window::ShownLayer { id: id as u16, rect, alpha }
    }).collect();
    comp.lock().unwrap().shown = Some(shown);
    Ok(guards_in_frame)
}

/// The frame deadline: one refresh interval, in ns (refresh is milli-Hz).
fn frame_deadline(refresh_mhz: u32) -> u32 {
    if refresh_mhz > 0 {
        (1_000_000_000_000u64 / u64::from(refresh_mhz)).min(u32::MAX as u64) as u32
    } else {
        16_000_000 // ~60 Hz fallback
    }
}

/// FRESCOD_MODE: `WxH` or `WxH@Hz` (Hz may have decimals: 59.94).
fn wanted_mode() -> Option<(u32, u32, u32)> {
    let v = std::env::var("FRESCOD_MODE").ok()?;
    let parsed = parse_mode(&v);
    if parsed.is_none() {
        eprintln!("frescod: FRESCOD_MODE={v}: want WxH or WxH@Hz; ignored");
    }
    parsed
}

fn parse_mode(v: &str) -> Option<(u32, u32, u32)> {
    let (size, hz) = match v.split_once('@') {
        Some((s, h)) => (s, Some(h)),
        None => (v, None),
    };
    let (w, h) = size.split_once('x')?;
    let mhz = match hz {
        Some(h) => (h.trim().parse::<f64>().ok()? * 1000.0).round() as u32,
        None => 0,
    };
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?, mhz))
}

/// Signal HDR10 and send frames as 10-bit PQ (hdr.rs) when FRESCOD_HDR=1,
/// the renderer's frames pass through the CPU, and the monitor takes PQ in
/// BT.2020; otherwise SDR in XRGB8888. Takes effect with the next commit.
/// Returns whether HDR is on; logs when that differs from `was`.
pub(crate) fn apply_hdr(dpy: &Display, output: u32, conn: &atrium_gpu::amd::ConnectorV2, can: bool, was: Option<bool>) -> bool {
    use atrium_gpu::amd::{Hdr, COLORIMETRY_BT2020, EOTF_PQ};
    let want = std::env::var("FRESCOD_HDR").is_ok_and(|v| v == "1");
    if want && conn.hdr && can {
        if let Ok((_, caps)) = dpy.hdr_at(output) {
            if caps.eotfs & (1 << EOTF_PQ) != 0 && caps.colorimetry & (1 << COLORIMETRY_BT2020) != 0 {
                /* SDR content: nothing brighter than reference white. */
                let white = hdr::SDR_WHITE_NITS as u16;
                let peak = if caps.max_nits == 0 { 1000 } else { caps.max_nits.min(10000) as u16 };
                if dpy.set_hdr_at(output, &Hdr::hdr10(peak, white, white)).is_ok() {
                    if was != Some(true) {
                        eprintln!("frescod: output {output}: HDR10 on (monitor peak {} cd/m2): the desktop at {white} cd/m2 white, 10-bit PQ",
                            caps.max_nits);
                    }
                    return true;
                }
            }
        }
    }
    if want && was != Some(false) {
        eprintln!("frescod: HDR asked for but {}; SDR",
            if !can { "the gpu renderer draws straight to scanout" } else { "the monitor doesn't take HDR10" });
    }
    let _ = dpy.set_hdr_at(output, &Hdr::default());
    false
}

/// Run `mode` with variable refresh: the monitor has a range that covers the
/// mode's refresh, and FRESCOD_VRR isn't 0. Frames then go up as soon as they
/// are rendered (no waiting for the next fixed refresh slot), and an idle
/// screen refreshes at the monitor's floor.
pub(crate) fn use_vrr(conn: &atrium_gpu::amd::ConnectorV2, mode: &ModeV2, identity: u64) -> bool {
    if std::env::var("FRESCOD_VRR").is_ok_and(|v| v == "0") || span::NO_VRR.lock().unwrap().contains(&identity) {
        return false;
    }
    let hz = (mode.refresh_mhz + 500) / 1000;
    conn.vrr.is_some_and(|(lo, hi)| (lo..=hi).contains(&hz))
}

/// Tell the WM side what the monitor offers (`OP_WM_DISPLAY_MODES`).
fn publish_modes(frontend: &Arc<Mutex<EnvelopeFrontend>>, modes: &[ModeV2], current: Option<usize>) {
    let list = modes.iter().map(|m| fresco_protocol::WmDisplayMode {
        width: m.width,
        height: m.height,
        refresh_mhz: m.refresh_mhz,
        preferred: m.flags & MODE_PREFERRED != 0,
    }).collect();
    frontend.lock().unwrap().set_display_modes(list, current.map_or(u32::MAX, |i| i as u32));
}

/// Discover bundles to load. atrium-core is mandatory; atrium-text is
/// optional (only fails if FRESCOD_BUNDLES explicitly names it).
///
/// FRESCOD_BUNDLES, colon-separated paths, takes precedence; otherwise
/// FRESCOD_BUNDLE (legacy single-path) is honoured for atrium-core and
/// atrium-text is searched for next to it.
fn bundle_paths() -> std::io::Result<Vec<PathBuf>> {
    if let Ok(list) = std::env::var("FRESCOD_BUNDLES") {
        let v: Vec<PathBuf> = list.split(':').filter(|s| !s.is_empty())
            .map(PathBuf::from).collect();
        if !v.is_empty() { return Ok(v); }
    }

    let mut out = Vec::new();

    let core_candidates: Vec<PathBuf> = if let Ok(p) = std::env::var("FRESCOD_BUNDLE") {
        vec![PathBuf::from(p)]
    } else {
        vec![
            Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
                .join("bundles/atrium-core"),
            PathBuf::from("/usr/local/share/atrium/bundles/atrium-core"),
        ]
    };
    let core = core_candidates.iter().find(|c|
        c.join("compute/op_rectangle.comp.spv").exists()
    ).ok_or_else(|| std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "atrium-core bundle not found; set FRESCOD_BUNDLE/FRESCOD_BUNDLES",
    ))?.clone();
    out.push(core.clone());

    /* atrium-text is best-effort: looked for as a sibling of atrium-core. */
    let text_candidates = [
        core.parent().map(|d| d.join("atrium-text")),
        Some(PathBuf::from("/usr/local/share/atrium/bundles/atrium-text")),
    ];
    for c in text_candidates.into_iter().flatten() {
        if c.join("compute/op_glyph_run.comp.spv").exists() {
            out.push(c);
            break;
        }
    }
    Ok(out)
}

/// Load the op bundles into the Vulkan renderer.
fn load_bundles(r: &mut HeadlessRenderer) -> Result<(), Box<dyn std::error::Error>> {
    for bp in bundle_paths()? {
        r.load_bundle(&bp).map_err(|e| format!("load_bundle({}): {e}", bp.display()))?;
        eprintln!("frescod: bundle loaded {}", bp.display());
    }
    eprintln!("frescod: total ops registered: {}", r.op_count());
    Ok(())
}

pub(crate) fn parse_idle_heartbeat_ms(val: Option<&str>) -> Option<Duration> {
    val.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
}

pub(crate) fn idle_heartbeat_from_env() -> Option<Duration> {
    parse_idle_heartbeat_ms(std::env::var("FRESCOD_IDLE_HEARTBEAT_MS").ok().as_deref())
}

pub(crate) fn io_other<E: std::fmt::Display>(e: E) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
}

#[cfg(test)]
mod idle_heartbeat_tests {
    use super::parse_idle_heartbeat_ms;
    use std::time::Duration;

    #[test]
    fn parse_idle_heartbeat_ms_handles_disabled_and_valid_values() {
        assert_eq!(parse_idle_heartbeat_ms(None), None);
        assert_eq!(parse_idle_heartbeat_ms(Some("")), None);
        assert_eq!(parse_idle_heartbeat_ms(Some("0")), None);
        assert_eq!(parse_idle_heartbeat_ms(Some("abc")), None);
        assert_eq!(parse_idle_heartbeat_ms(Some("1000")), Some(Duration::from_secs(1)));
        assert_eq!(parse_idle_heartbeat_ms(Some(" 2500 ")), Some(Duration::from_millis(2500)));
    }
}
