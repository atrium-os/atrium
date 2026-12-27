//! commit-probe <mode> <MiB> [path]
//!
//!   heap N        touch N MiB of heap, 16 MiB at a time (a refused step aborts, as any
//!                 Rust program does)
//!   try N         the same through try_reserve: prints where it was refused, exit 3
//!   fork N        touch N MiB, then fork(): prints the child's pid or the error
//!   spawn N       touch N MiB, then start /usr/bin/true the way std does (posix_spawn)
//!   file N PATH   write N MiB to PATH (a memory filesystem's pages)
//!   shm N         touch N MiB of an anonymous shared memory object
//!
//! Every mode prints "held" and waits for a line on stdin before it lets go, so the
//! caller can read the jail's counters while the memory is in use.

use std::ffi::{c_int, c_void};
use std::io::{BufRead, Write};

extern "C" {
    fn fork() -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn _exit(code: c_int) -> !;
    fn shm_open(path: *const u8, flags: c_int, mode: c_int) -> c_int;
    fn ftruncate(fd: c_int, len: i64) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
}
const MIB: usize = 1024 * 1024;
const STEP: usize = 16;

fn touch(v: &mut Vec<u8>, mib: usize) {
    let old = v.len();
    v.resize(old + mib * MIB, 0);
    for i in (old..v.len()).step_by(4096) {
        v[i] = 1;
    }
}

fn hold() {
    println!("held");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (Some(mode), Some(n)) = (a.get(1), a.get(2).and_then(|s| s.parse::<usize>().ok())) else {
        eprintln!("usage: commit-probe heap|try|fork|spawn|file|shm <MiB> [path]");
        std::process::exit(2);
    };
    let err = || std::io::Error::last_os_error();
    let mut heap: Vec<Vec<u8>> = Vec::new();
    let mut got = 0;
    match mode.as_str() {
        "heap" | "fork" | "spawn" => {
            while got < n {
                let mut v = Vec::new();
                touch(&mut v, STEP);
                heap.push(v);
                got += STEP;
                println!("heap: {got} MiB");
            }
            if mode == "fork" {
                // SAFETY: plain fork; the child only calls _exit.
                let pid = unsafe { fork() };
                if pid < 0 {
                    println!("fork: refused: {}", err());
                } else if pid == 0 {
                    // SAFETY: async-signal-safe exit of the child.
                    unsafe { _exit(0) }
                } else {
                    let mut st = 0;
                    // SAFETY: waits for the child just made.
                    unsafe { waitpid(pid, &mut st, 0) };
                    println!("fork: ok");
                }
            }
            if mode == "spawn" {
                match std::process::Command::new("/usr/bin/true").status() {
                    Ok(s) => println!("spawn: ok ({s})"),
                    Err(e) => println!("spawn: refused: {e}"),
                }
            }
        }
        "try" => {
            while got < n {
                let mut v: Vec<u8> = Vec::new();
                if v.try_reserve_exact(STEP * MIB).is_err() {
                    println!("try: refused at {got} MiB");
                    std::process::exit(3);
                }
                touch(&mut v, STEP);
                heap.push(v);
                got += STEP;
            }
            println!("try: all {got} MiB");
        }
        "file" => {
            let Some(path) = a.get(3) else { std::process::exit(2) };
            let block = vec![7u8; MIB];
            match std::fs::File::create(path) {
                Ok(mut f) => {
                    while got < n {
                        if let Err(e) = f.write_all(&block) {
                            println!("file: refused at {got} MiB: {e}");
                            break;
                        }
                        got += 1;
                    }
                    println!("file: wrote {got} MiB");
                }
                Err(e) => println!("file: cannot create: {e}"),
            }
        }
        "shm" => {
            // SAFETY: SHM_ANON is the documented sentinel path (1); the calls are checked.
            unsafe {
                let fd = shm_open(1 as *const u8, 2 /* O_RDWR */, 0o600);
                if fd < 0 || ftruncate(fd, (n * MIB) as i64) != 0 {
                    println!("shm: refused at setup: {}", err());
                } else {
                    let p = mmap(std::ptr::null_mut(), n * MIB, 3, 1 /* MAP_SHARED */, fd, 0);
                    if p as isize == -1 {
                        println!("shm: refused at map: {}", err());
                    } else {
                        let p = p as *mut u8;
                        for off in (0..n * MIB).step_by(4096) {
                            p.add(off).write(1);
                        }
                        println!("shm: touched {n} MiB");
                    }
                }
            }
        }
        _ => std::process::exit(2),
    }
    hold();
    drop(heap);
}
