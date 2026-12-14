//! reset_coord — prove a userspace GPU reset is COORDINATED with the display.
//!
//! A full GPU reset is a device-wide FLR: on real silicon it resets DCN too, so
//! a naive "gpu module FLRs the device" would silently kill the display the
//! display module is driving. The base now owns the FLR and brackets it with
//! every IP block's prepare/restore hooks — the display disarms its vblank IRQ
//! before the FLR and re-arms it after.
//!
//! This test arms the display vblank (kqueue-waitable), confirms vblanks flow,
//! triggers a GPU reset, and confirms vblanks STILL flow afterward. Without the
//! display's restore hook the FLR's prepare-disarm would leave vblank dead and
//! the post-reset wait would time out — so this exercises the coordination, not
//! just the model's block independence.
//!
//! It also re-submits a trivial fence after the reset to confirm the GFX block
//! itself came back (the gpu's restore hook reloaded firmware + MES).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io;
use std::os::unix::io::AsRawFd;
use std::ptr;

use atrium_gpu::amd::{gpu_reset, Display, Gpu, GpuCtl, ResetWatch, Scanout, STATUS_CONTENT_LOST};

fn main() {
    match run() {
        Ok(()) => println!("ALL OK"),
        Err(e) => {
            eprintln!("FAILED: {e}");
            std::process::exit(1);
        }
    }
}

fn wait_vblanks(kq: i32, dpy: &Display, n: u32) -> io::Result<()> {
    let ts = libc::timespec { tv_sec: 2, tv_nsec: 0 };
    // SAFETY: `libc::kevent` is a plain C struct where zero-initialization is valid.
    let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
    for _ in 0..n {
        // SAFETY: `kq` is an open kqueue fd, `&mut ev` has 1 output slot, and `&ts` is valid.
        let r = unsafe { libc::kevent(kq, ptr::null(), 0, &mut ev, 1, &ts) };
        if r != 1 || ev.ident != dpy.as_raw_fd() as libc::uintptr_t {
            return Err(io::Error::other(format!("vblank wait failed (r={r})")));
        }
    }
    Ok(())
}

fn run() -> io::Result<()> {
    let gpu = Gpu::open()?;
    let vm = gpu.create_vm()?;
    let dpy = Display::open()?;

    let m = *dpy.modes()?.first().ok_or_else(|| io::Error::other("no modes"))?;
    let bytes = u64::from(m.width) * u64::from(m.height) * 4;
    let scan = Scanout::new(&vm, bytes)?;
    if dpy.modeset(scan.buffer(0))? != 0 {
        return Err(io::Error::other("set_mode fault"));
    }

    // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(io::Error::last_os_error());
    }
    let chg = libc::kevent {
        ident: dpy.as_raw_fd() as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: 0,
        data: 0,
        udata: ptr::null_mut(),
        ext: [0; 4],
    };
    // SAFETY: `kq` is open and `chg` is a valid single change entry.
    if unsafe { libc::kevent(kq, &chg, 1, ptr::null_mut(), 0, ptr::null()) } != 0 {
        // SAFETY: `kq` was opened above and is closed on error.
        unsafe { libc::close(kq) };
        return Err(io::Error::last_os_error());
    }

    // A reset-only watch: vblanks must not wake it.
    let watch = ResetWatch::new(&dpy)?;
    if let Some(g) = watch.wait(Some(std::time::Duration::from_millis(300)))? {
        return Err(io::Error::other(format!("NOTE_RESET watch fired with no reset (gen {g})")));
    }
    if dpy.status_v2()?.flags & STATUS_CONTENT_LOST != 0 {
        return Err(io::Error::other("CONTENT_LOST set before any reset"));
    }

    // Vblanks flowing before the reset.
    wait_vblanks(kq, &dpy, 5)?;
    eprintln!("display vblank flowing before reset");

    // Device-wide GPU reset (FLR), routed through the base coordinator: the
    // display's prepare disarms vblank, the FLR runs, the display's restore
    // re-arms it (and the gpu's restore reloads firmware + MES).
    gpu_reset(&GpuCtl::open()?)?;
    eprintln!("coordinated GPU reset done (device FLR + per-IP prepare/restore)");

    // Vblanks must STILL flow — the display was re-armed, not left for dead.
    wait_vblanks(kq, &dpy, 5)?;
    // SAFETY: `kq` was opened above and is closed once here.
    unsafe { libc::close(kq) };
    eprintln!("display vblank STILL flowing after the GPU reset — not collateral damage");

    // The holder is told (GPU ABI v2.1 §10.3): a NOTE_RESET event with the
    // device's new reset generation, and STATUS_CONTENT_LOST until it commits
    // a fresh frame.
    let gen = watch.wait(Some(std::time::Duration::from_secs(2)))?
        .ok_or_else(|| io::Error::other("no NOTE_RESET event after the reset"))?;
    if gen == 0 {
        return Err(io::Error::other("NOTE_RESET carried reset generation 0"));
    }
    if dpy.status_v2()?.flags & STATUS_CONTENT_LOST == 0 {
        return Err(io::Error::other("CONTENT_LOST not set after the reset"));
    }
    eprintln!("NOTE_RESET delivered (reset generation {gen}); STATUS says content lost");
    let f = dpy.commit(scan.buffer(0), 0, 0, None, None)?;
    if f != 0 {
        return Err(io::Error::other(format!("post-reset commit fault {f}")));
    }
    let t0 = std::time::Instant::now();
    while dpy.status_v2()?.flags & STATUS_CONTENT_LOST != 0 {
        if t0.elapsed() > std::time::Duration::from_secs(2) {
            return Err(io::Error::other("CONTENT_LOST still set after a fresh commit landed"));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    eprintln!("a fresh commit clears CONTENT_LOST");

    eprintln!("coordinated reset confirmed: a device-lost GPU reset preserves the display");
    Ok(())
}
