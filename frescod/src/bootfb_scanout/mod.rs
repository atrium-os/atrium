//! Safe-mode / zero-GPU-driver BootFb scanout backend (`/dev/atrium-bootfb0`).
//!
//! Renders the full Atrium desktop via `Backend::Compute` (Tier-2 CPU) with
//! `vm = None` and blits only dirty rectangles (`c.damage`, or the full frame
//! on first present) into the write-combining firmware framebuffer exposed by
//! `atrium_bootfb.ko` (UEFI GOP, BIOS VESA `vt_vbefb`, or arm64 FDT
//! `simple-framebuffer`).
//!
//! Selected when `FRESCOD_SCANOUT=bootfb` is set, or automatically when
//! `/dev/atrium-display0` is absent and `/dev/atrium-bootfb0` exists (unless
//! `FRESCOD_HEADLESS_PNG` is set, which takes precedence as before).

pub mod pointer;
pub mod policy;
pub use policy::{
    bootfb_hz, bootfb_output, compute_blit_rect, parse_scale_milli, select_scanout, ScanoutMode,
    BOOTFB_OUTPUT_ID, DEFAULT_BOOTFB_DEV, DEFAULT_DISPLAY_DEV,
};

use atrium_bootfb::BootFb;
use fresco_protocol::WmDisplayMode;
use fresco_scene_server::cas::store::CasStore;
use fresco_scene_server::command::envelope_frontend::EnvelopeFrontend;
use fresco_scene_server::scene::graph::SceneGraph;
use fresco_scene_server::scene::slots::SlotTable;
use fresco_scene_server::window::{Compositor, DisplayEvent};

use crate::{
    activation, animating, chrome, drag, fenestra_sock, fenestra_uids, injector_reader, io_other,
    island_idle_timeout, lock, notify, redraw, render_backend::Backend, render_one_frame, route,
    screen, socket_server, split, sprites, tactus_client, video, viewed,
};

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Resolve the BootFb device path from `FRESCOD_BOOTFB_DEV` or the default.
pub fn bootfb_device_path() -> String {
    std::env::var("FRESCOD_BOOTFB_DEV")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BOOTFB_DEV.to_string())
}

/// Select the scanout backend using the process environment and `/dev` nodes.
pub fn select_scanout_from_env() -> Result<(ScanoutMode, String), String> {
    let env_val = std::env::var("FRESCOD_SCANOUT").ok();
    let bootfb_dev = bootfb_device_path();
    let display_exists = Path::new(DEFAULT_DISPLAY_DEV).exists();
    let bootfb_exists = Path::new(&bootfb_dev).exists();
    let mode = select_scanout(env_val.as_deref(), display_exists, bootfb_exists)?;
    if mode == ScanoutMode::BootFb && !display_exists && env_val.is_none() {
        eprintln!(
            "frescod: {DEFAULT_DISPLAY_DEV} absent; falling back to BootFb scanout ({bootfb_dev})"
        );
    }
    Ok((mode, bootfb_dev))
}

impl pointer::Screen for BootFb {
    fn frame(&mut self, frame: &[u32], r: pointer::Rect) {
        let (w, h) = (self.width(), self.height());
        self.blit_damage(frame, w, h, r);
    }
    fn image(&mut self, px: &[u32], w: u32, at: (u32, u32)) {
        self.blit_at(px, w, at);
    }
}

fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run the full `frescod` compositor scanning out directly to `/dev/atrium-bootfb0`
/// using `Backend::Compute` with `vm = None`.
pub fn run_bootfb(device_path: &str) -> std::io::Result<()> {
    let mut fb = BootFb::open_path(device_path)?;
    let dw = fb.width();
    let dh = fb.height();
    let hz = bootfb_hz(std::env::var("FRESCOD_BOOTFB_HZ").ok().as_deref());
    let refresh_mhz = hz.saturating_mul(1000);
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(hz));

    let scale_env = std::env::var("FRESCOD_SCALE").ok();
    if let Some(ref raw) = scale_env {
        if parse_scale_milli(raw).is_none() {
            eprintln!("frescod-bootfb: ignoring invalid FRESCOD_SCALE={raw:?}");
        }
    }
    let mut ui_size_override: Option<u32> = None;
    let out = bootfb_output(dw, dh, refresh_mhz, scale_env.as_deref(), ui_size_override);

    if let Ok(req) = std::env::var("FRESCOD_RENDERER") {
        if req != "compute" {
            eprintln!("frescod-bootfb: overriding FRESCOD_RENDERER={req} -> compute (Tier-2 CPU)");
        }
    }
    let mut renderer = Backend::new_compute(dw, dh).map_err(io_other)?;
    eprintln!(
        "frescod-bootfb: {device_path} ({:?}) {dw}x{dh} {}bpp stride={} layout={:?} @ {hz}Hz scale={} renderer={}",
        fb.source(),
        fb.bpp(),
        fb.stride(),
        fb.pixel_layout(),
        out.scale_milli,
        renderer.name(),
    );

    let cas = Arc::new(Mutex::new(CasStore::new()));
    let scene = Arc::new(Mutex::new(SceneGraph::new()));
    let slots = Arc::new(Mutex::new(SlotTable::new()));
    let comp = Arc::new(Mutex::new(Compositor::new_with_window0(scene, slots)));
    lock_or_recover(&comp).mint_embed_tokens = true;

    let (ev_tx, ev_rx) = mpsc::channel();
    lock_or_recover(&comp).set_event_sink(ev_tx.clone());

    let frontend = Arc::new(Mutex::new(EnvelopeFrontend::new(cas, comp.clone())));
    {
        let mut fe = lock_or_recover(&frontend);
        fe.set_notification_may(Some(Box::new(notify::may)));
        fe.set_chrome_may(Some(Box::new(notify::chrome_may)));
        fe.set_hud_may(Box::new(notify::hud_may));
        fe.set_display_mode(dw, dh, refresh_mhz);
        fe.set_display_modes(
            vec![WmDisplayMode {
                width: dw,
                height: dh,
                refresh_mhz,
                preferred: true,
            }],
            0,
        );
        fe.set_outputs(vec![out]);
        screen::set_outputs(fe.display_outputs().outputs);
    }
    screen::set(dw, dh, refresh_mhz);

    let sock_path = std::env::var("FRESCOD_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco/fresco.sock"));
    let wm_sock = Some(
        std::env::var("FRESCOD_WM_SOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/atrium/sockets/fresco-wm/fresco-wm.sock")),
    );

    let redraw = redraw::RedrawSignal::new();
    activation::set_redraw(redraw.clone());
    lock::watch(comp.clone(), redraw.clone(), notify::shown);
    viewed::set_redraw(redraw.clone());
    let _ = socket_server::CHROME_PRESS.set(viewed::press_live);
    route::watch(redraw.clone());
    if renderer.takes_pixels() {
        let _ = fresco_scene_server::video::SINK.set(Box::new(video::Direct {
            redraw: redraw.clone(),
        }));
    }

    let split = split::Broker::from_env(
        comp.clone(),
        redraw.clone(),
        (dw, dh, refresh_mhz),
        renderer.takes_frames(),
        renderer.wants_pixels(),
    );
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
        lock_or_recover(&frontend).set_strip_pt(crate::strip_pt_from_env());
        b.set_subs(event_subs.clone());
        if let Ok(p) = std::env::var("FRESCOD_CHROME_SOCK") {
            b.serve_chrome(Path::new(&p))?;
        }
        if let Some(p) = fenestra_sock() {
            b.serve_fenestra(&p, fenestra_uids()?, ev_tx.clone())?;
        }
    }
    let gm_sock = crate::game_mode::default_socket_path();
    let wake = redraw.clone();
    if let Err(e) = crate::game_mode::serve(&gm_sock, Some(Box::new(move || wake.wake()))) {
        eprintln!("frescod: game-mode socket {} unavailable ({e}); continuing without KEEP_SCREEN_ON socket", gm_sock.display());
    }
    socket_server::install_embed_client(
        socket_server::Shared {
            frontend: frontend.clone(),
            lane: None,
            redraw: redraw.clone(),
            hand_off: split.as_ref().map(|b| b.hand_off()),
        },
        event_subs.clone(),
    );
    socket_server::spawn_event_fanout(ev_rx, event_subs, redraw.clone(), comp.clone());
    activation::start(comp.clone());
    drag::install(comp.clone());

    tactus_client::spawn(ev_tx.clone(), comp.clone(), tactus_client::socket(), (dw, dh));
    if let Ok(sock) = std::env::var("FRESCOD_INPUT_SOCK") {
        injector_reader::spawn(ev_tx.clone(), comp.clone(), dw, dh, sock);
    }

    let base_heartbeat = crate::idle_heartbeat_from_env();
    const HEARTBEAT_COST_FACTOR: u32 = 8;
    let mut heartbeat = base_heartbeat;
    let mut last_gen: u64 = 0;
    let mut next_compose_seq: u64 = 1;
    let mut presented_first = false;
    let mut was_blanked = false;
    let mut handled_resume_gen = crate::game_mode::resume_generation();
    let mut viewed_buf: Vec<u8> = Vec::new();
    let mut viewed_u32: Vec<u32> = Vec::new();
    let mut arrow = pointer::Pointer::new();
    let mut last_render = Instant::now();
    let mut last_present = Instant::now()
        .checked_sub(frame_period)
        .unwrap_or_else(Instant::now);
    let island_idle = island_idle_timeout();

    loop {
        let next_island = socket_server::retire_idle_islands(&comp, island_idle);

        // Apply UI size requests from the WM / installer accessibility controls.
        let ui_reqs = lock_or_recover(&frontend).take_ui_size_requests();
        let mut scale_changed = false;
        for r in ui_reqs {
            if r.identity == BOOTFB_OUTPUT_ID || r.identity == 0 {
                ui_size_override = (r.ui_size_milli != 0).then_some(r.ui_size_milli);
                scale_changed = true;
            }
        }
        if scale_changed {
            let updated = bootfb_output(dw, dh, refresh_mhz, scale_env.as_deref(), ui_size_override);
            let info = {
                let mut fe = lock_or_recover(&frontend);
                fe.set_outputs(vec![updated]);
                screen::set_outputs(fe.display_outputs().outputs);
                fe.set_display_mode(dw, dh, refresh_mhz);
                fe.display_info()
            };
            let _ = ev_tx.send(DisplayEvent::DisplayChanged {
                width: info.width,
                height: info.height,
                refresh_mhz: info.refresh_mhz,
                reserved_top: info.reserved_top,
                scale_milli: info.scale_milli,
            });
            last_gen = 0;
        }

        if let Some(b) = split.as_deref() {
            if viewed::take_disconnect() {
                b.disconnect();
            }
            if viewed::live() && b.viewed() != viewed::live_label().is_some() {
                viewed::set_live(b.viewed());
                last_gen = 0;
            }
            if !viewed::live() {
                let on = b.viewed();
                match viewed::phase() {
                    viewed::Phase::Viewed if !on => viewed::end(),
                    p if on && p != viewed::Phase::Viewed => {
                        let sc = lock_or_recover(&frontend).display_info().scale_milli;
                        viewed::begin_on(Some(0), dw, dh, sc);
                        last_gen = 0;
                    }
                    _ => {}
                }
                if viewed::poll(lock::current().is_some()) {
                    presented_first = false;
                    last_gen = 0;
                }
            }
            b.drain_pending_output_releases_with(|released| {
                renderer.release_retained_outputs(released);
            });
        }

        let mut cur = redraw.current();
        let blanked_now = crate::game_mode::should_blank();
        let blank_toggled = blanked_now != was_blanked;
        let cur_resume_gen = crate::game_mode::resume_generation();
        let resume_due = cur_resume_gen != handled_resume_gen;
        if resume_due {
            handled_resume_gen = cur_resume_gen;
        }
        if blank_toggled {
            was_blanked = blanked_now;
            presented_first = false;
        } else if resume_due && !blanked_now {
            presented_first = false;
        }
        if blanked_now && !blank_toggled {
            last_gen = cur;
        } else if blank_toggled || resume_due {
            cur = redraw.current();
        }
        let heartbeat_due = heartbeat.is_some_and(|hb| last_render.elapsed() >= hb);
        let now_ns = video::monotonic_ns();
        let video_at = video::VIDEOS.next_due();
        let video_due = video_at.is_some_and(|t| t <= now_ns);
        let warming = renderer.sprites_warming();
        let warm_due = warming && last_render.elapsed() >= sprites::WARM_POLL;

        if cur == last_gen && !blank_toggled && !resume_due && !heartbeat_due && !video_due && !warm_due {
            let mut until_beat: Option<Duration> =
                heartbeat.map(|hb| hb.saturating_sub(last_render.elapsed()));
            let clamp_wait = |cur_wait: &mut Option<Duration>, cand: Duration| {
                *cur_wait = Some(match *cur_wait {
                    Some(prev) => prev.min(cand),
                    None => cand,
                });
            };
            if let Some(t) = video_at {
                clamp_wait(&mut until_beat, Duration::from_nanos(t.saturating_sub(now_ns)));
            }
            if warming {
                clamp_wait(&mut until_beat, sprites::WARM_POLL.saturating_sub(last_render.elapsed()));
            }
            if let Some(left) = next_island {
                clamp_wait(&mut until_beat, left);
            }
            redraw.wait_past_opt(last_gen, until_beat);
            continue;
        }

        // Pace presents cleanly to 30–60 Hz without a hardware vblank fence.
        if presented_first {
            let since = last_present.elapsed();
            if since < frame_period {
                std::thread::sleep(frame_period - since);
            }
        }

        // Snapshot generation AFTER pacing sleep so bursts coalesce into one frame.
        last_gen = redraw.current();
        let t_render = Instant::now();
        let seq = next_compose_seq;
        next_compose_seq = next_compose_seq.wrapping_add(1).max(1);

        let guards = render_one_frame(
            &mut renderer,
            &frontend,
            &comp,
            split.as_deref(),
            dw,
            dh,
            Some(seq),
        )
        .map_err(io_other)?;
        crate::capture::serve(&renderer, &comp, dw, dh);

        // Remote viewing override: show the viewed screen (or black) instead of desktop.
        let need_bytes = (dw as usize)
            .checked_mul(dh as usize)
            .and_then(|px| px.checked_mul(4));
        if viewed::active() {
            if let Some(nb) = need_bytes {
                if viewed_buf.len() != nb {
                    viewed_buf.resize(nb, 0);
                }
                if viewed::fill_for(0, dw, dh, &mut viewed_buf) {
                    viewed_u32.clear();
                    viewed_u32.extend(
                        viewed_buf
                            .chunks_exact(4)
                            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])),
                    );
                    fb.blit_full(&viewed_u32, dw, dh);
                    // Force full desktop repaint once remote viewing ends.
                    presented_first = false;
                }
            }
        } else if let Some((target, tw, th)) = renderer.compute_target() {
            let rect = compute_blit_rect(presented_first, renderer.damage(), dw, dh);
            // The renderer's frame is as large as the screen, or it isn't shown.
            if (tw, th) == (dw, dh) {
                let (at, scale) = {
                    let g = lock_or_recover(&comp);
                    (g.cursor, g.new_scale_milli)
                };
                let at = (tactus_client::pointer_seen() && !blanked_now).then_some(at);
                arrow.present(&mut fb, target, (dw, dh), rect, at, scale);
                presented_first |= rect.is_some();
            }
        }

        last_present = Instant::now();
        video::VIDEOS.landed(video::monotonic_ns(), &comp);
        if let Some(b) = split.as_deref() {
            b.end_output_compose_with(seq, |released| {
                renderer.release_retained_outputs(released);
            });
        }
        if !viewed::active() {
            let landed_ns = activation::now_ns();
            for guard in guards {
                guard.landed(&comp, landed_ns);
            }
        }
        if animating() {
            redraw.wake();
        }
        if let Some(base) = base_heartbeat {
            heartbeat = Some(base.max(t_render.elapsed() * HEARTBEAT_COST_FACTOR));
        }
        last_render = Instant::now();
    }
}
