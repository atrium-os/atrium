//! bo_share — prove BO sharing across address spaces (Phase 4 "share").
//!
//! A BO is independent of any VM (ABI-v2), and its fd is `DFLAG_PASSABLE`, so the
//! same buffer binds into many VMs — the compositor-imports-a-client-buffer path.
//! Here we model the cross-process transport with `dup` (exactly what SCM_RIGHTS
//! hands the receiver: an independent fd to the same underlying file), bind the
//! shared BO into a second VM, and prove (1) CPU-visible shared memory and
//! (2) a GPU write in VM2 is visible through VM1's mapping.
//!
//! Build: cargo build --target aarch64-unknown-freebsd --bin bo_share
//! Run (gpusim guest): /tmp/bo_share
//! Check compositor import retention on ABI rev 5 (model or silicon):
//! (ulimit -n 24 && /tmp/bo_share --import-lifetime)

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd, OwnedFd};

use atrium_gpu::amd::{Bo, Gpu, Vm, ENGINE_COMPUTE};

const PM4_TYPE3: u32 = 3;
const IT_DISPATCH_DIRECT: u32 = 0x15;
const IT_SET_SH_REG: u32 = 0x76;
const SIM_COMPUTE_KERNEL: u32 = 0x200;
const KERNEL_INC: u32 = 2;

fn type3(opcode: u32, body: u32) -> u32 {
    (PM4_TYPE3 << 30) | (((body - 1) & 0x3fff) << 16) | (opcode << 8)
}
fn as_bytes(words: &[u32]) -> Vec<u8> {
    let mut v = Vec::with_capacity(words.len() * 4);
    for w in words {
        v.extend_from_slice(&w.to_le_bytes());
    }
    v
}

fn main() {
    let result = if std::env::args().nth(1).as_deref() == Some("--import-lifetime") {
        import_lifetime()
    } else {
        run()
    };
    match result {
        Ok(()) => println!("ALL OK"),
        Err(e) => {
            eprintln!("FAILED: {e}");
            std::process::exit(1);
        }
    }
}

fn duplicate_bo(bo: &Bo<'_>) -> io::Result<OwnedFd> {
    // SAFETY: bo owns this descriptor throughout the duplicate.
    unsafe { BorrowedFd::borrow_raw(bo.as_raw_fd()) }.try_clone_to_owned()
}

// The raw import API transfers ownership only when the bind succeeds.
fn import<'a>(vm: &Vm<'a>, fd: OwnedFd, size: u64) -> io::Result<Bo<'a>> {
    let imported = vm.import(fd.as_raw_fd(), size)?;
    let _ = fd.into_raw_fd();
    Ok(imported)
}

fn import_lifetime() -> io::Result<()> {
    let gpu = Gpu::open()?;
    let producer = gpu.create_vm()?;
    let compositor = gpu.create_vm()?;
    let surface = producer.alloc(4096, 0)?;
    surface.write(0, b"frame")?;

    // Leave a single free descriptor. A share needs one BO duplicate and
    // one VM duplicate. The dedicated probe runs with a small fd limit.
    let mut files = Vec::new();
    loop {
        match File::open("/dev/null") {
            Err(e) if e.raw_os_error() == Some(libc::EMFILE) => break,
            Err(e) => return Err(e),
            Ok(f) => files.push(f),
        }
        if files.len() == 32 {
            return Err(io::Error::other("run the import check with ulimit -n 24"));
        }
    }
    drop(files.pop().ok_or_else(|| io::Error::other("missing test descriptor"))?);
    match compositor.share(&surface, true) {
        Err(e) if e.raw_os_error() == Some(libc::EMFILE) => (),
        Err(e) => return Err(e),
        Ok(_) => return Err(io::Error::other("bound a surface without a release descriptor")),
    }
    let transferred = duplicate_bo(&surface)?;
    match compositor.import(transferred.as_raw_fd(), surface.size()) {
        Err(e) if e.raw_os_error() == Some(libc::EMFILE) => (),
        Err(e) => return Err(e),
        Ok(_) => {
            let _ = transferred.into_raw_fd();
            return Err(io::Error::other("imported a BO without a release descriptor"));
        }
    }
    drop(files);

    let first = compositor.share(&surface, true)?;
    match compositor.share(&surface, true) {
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => (),
        _ => return Err(io::Error::other("expected one live binding for the shared surface")),
    }
    drop(first);
    let second = import(&compositor, transferred, surface.size())?;
    drop(surface);
    drop(producer);
    match compositor.share(&second, true) {
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => (),
        _ => return Err(io::Error::other("lost the compositor binding after producer exit")),
    }
    let mut bytes = [0; 5];
    second.read(0, &mut bytes)?;
    if bytes != *b"frame" {
        return Err(io::Error::other("import lost the completed contents after producer exit"));
    }
    eprintln!("import lifetime OK: both fd refusals, live binding, release, rebind and producer exit");
    Ok(())
}

fn run() -> io::Result<()> {
    let gpu = Gpu::open()?;
    let vm1 = gpu.create_vm()?;
    let vm2 = gpu.create_vm()?;

    // A BO allocated + bound in VM1.
    let shared = vm1.alloc(4096, 0)?;
    shared.write(0, &as_bytes(&[100, 200, 300, 400]))?;

    // Transport the fd to "another consumer" (dup == what SCM_RIGHTS delivers)
    // and import it into VM2 — same memory, independent GPU-VA.
    let imported = import(&vm2, duplicate_bo(&shared)?, shared.size())?;

    // (1) CPU shared memory: VM2's view reads back what VM1 wrote.
    let mut out = [0u8; 16];
    imported.read(0, &mut out)?;
    let got: Vec<u32> = out.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    if got != vec![100, 200, 300, 400] {
        return Err(io::Error::other(format!("cpu-share: VM2 saw {got:?}, want [100,200,300,400]")));
    }
    eprintln!(
        "cpu-share OK: VM1 va={:#x} wrote, VM2 va={:#x} read the same memory",
        shared.gpu_va(),
        imported.gpu_va()
    );

    // (2) GPU write in VM2 is visible through VM1's mapping: an INC kernel on
    // VM2 reads a private src and writes the SHARED BO (at VM2's VA); VM1 then
    // reads the shared BO and must see the incremented values.
    let src = vm2.alloc(4096, 0)?;
    let ring = vm2.alloc(4096, 0)?;
    src.write(0, &as_bytes(&[10, 20, 30, 40]))?;
    let dst_va = imported.gpu_va();
    let src_va = src.gpu_va();
    let mut r: Vec<u32> = vec![
        type3(IT_SET_SH_REG, 6),
        SIM_COMPUTE_KERNEL,
        KERNEL_INC,
        (src_va & 0xffff_ffff) as u32,
        (src_va >> 32) as u32,
        (dst_va & 0xffff_ffff) as u32,
        (dst_va >> 32) as u32,
    ];
    r.push(type3(IT_DISPATCH_DIRECT, 3));
    r.extend_from_slice(&[4, 1, 1]);
    ring.write(0, &as_bytes(&r))?;
    vm2.submit(&ring, r.len() as u32, ENGINE_COMPUTE, None)?;

    // Read the shared BO through VM1's ORIGINAL handle.
    let mut out2 = [0u8; 16];
    shared.read(0, &mut out2)?;
    let got2: Vec<u32> = out2.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    if got2 != vec![11, 21, 31, 41] {
        return Err(io::Error::other(format!(
            "gpu-share: VM1 saw {got2:?} after VM2's GPU wrote, want [11,21,31,41]"
        )));
    }
    eprintln!("gpu-share OK: VM2's GPU INC wrote the shared BO; VM1 reads {got2:?}");
    Ok(())
}
