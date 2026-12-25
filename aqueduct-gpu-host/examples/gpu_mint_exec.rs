//! gpu_mint_exec JAIL[:UID] PROGRAM [ARGS]: mint a GPU device descriptor as
//! the broker does, with the broker's default limits, accounted to jail id
//! JAIL and to the person UID (0 when left out), and run PROGRAM with it (`ATRIUM_GPU_DEVICE_FD`). For checks
//! that probe what a minted client can do; needs the control node.

use std::os::unix::process::CommandExt;

fn main() {
    let mut args = std::env::args().skip(1);
    let account = args.next().and_then(|a| {
        let (jail, uid) = a.split_once(':').unwrap_or((&a, "0"));
        Some((jail.parse::<i32>().ok()?, uid.parse::<u32>().ok()?))
    });
    let (Some((jail, uid)), Some(program)) = (account, args.next()) else {
        eprintln!("usage: gpu_mint_exec JAIL[:UID] PROGRAM [ARGS]");
        std::process::exit(2);
    };
    let limits = aqueduct_gpu_host::broker::ClientLimits::default();
    let device = match aqueduct_gpu_host::broker::mint_device(uid, jail, limits) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("gpu_mint_exec: {e}");
            std::process::exit(2);
        }
    };
    let fd = device.as_raw_fd();
    // SAFETY: `fd` is this process's open descriptor; clearing FD_CLOEXEC
    // lets the program started below inherit it.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } != 0 {
        eprintln!("gpu_mint_exec: {}", std::io::Error::last_os_error());
        std::process::exit(2);
    }
    println!("minted for jail {jail}, uid {uid}: {limits}");
    let e = std::process::Command::new(&program).args(args).env("ATRIUM_GPU_DEVICE_FD", fd.to_string()).exec();
    eprintln!("gpu_mint_exec: {program}: {e}");
    std::process::exit(2);
}
