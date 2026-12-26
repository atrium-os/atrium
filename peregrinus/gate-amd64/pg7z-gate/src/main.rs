//! Entry program of the Peregrinus 7-Zip gate bundle.
//!
//! An app's entry must be a native ELF, so this stands where
//! `peregrinus-launch` will once `libperegrinus` follows current Vaahana.
//! The `app` system call class has no fork, so one launch is one process:
//! each launch runs the next step by replacing itself with
//! `bin/vaahana-x86 win/7za.exe <step>` (add, test, extract), and the
//! fourth launch compares what came back and probes the jail from inside.
//! Lines it prints start with `ok ` or `FAIL `; the last launch ends with
//! `PEREGRINUS-7Z-DONE <failures>`.

use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

struct Gate {
    failed: u32,
}

impl Gate {
    fn check(&mut self, good: bool, what: &str) {
        if good {
            println!("ok {what}");
        } else {
            self.failed += 1;
            println!("FAIL {what}");
        }
    }
}

fn main() {
    let mut g = Gate { failed: 0 };
    let me = std::env::current_exe().unwrap_or_default();
    let bundle: PathBuf = me.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default();
    let vaahana = bundle.join("bin/vaahana-x86");
    let zip = bundle.join("win/7za.exe");
    let src = bundle.join("src");
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    let work = home.join("pg7z-work");
    let step_file = work.join("step");
    let step: u32 = fs::read_to_string(&step_file).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
    if step == 0 {
        let _ = fs::remove_dir_all(&work);
        g.check(fs::create_dir_all(&work).is_ok(), "the app's home is writable");
    }
    println!("step {step} bundle={} home={}", bundle.display(), home.display());

    let src_arg = src.display().to_string();
    let steps: [&[&str]; 3] = [&["a", "t.7z", &src_arg], &["t", "t.7z"], &["x", "t.7z", "-oout"]];
    if let Some(args) = usize::try_from(step).ok().and_then(|i| steps.get(i)) {
        if fs::write(&step_file, (step + 1).to_string()).is_err() {
            println!("FAIL could not record the step");
            std::process::exit(1);
        }
        // Replaces this process; returns only when the exec failed.
        let e = Command::new(&vaahana).arg(&zip).args(*args).current_dir(&work).stdin(Stdio::null()).exec();
        println!("FAIL exec of the runtime: {e}");
        std::process::exit(1);
    }
    let _ = fs::remove_file(&step_file);

    g.check(work.join("t.7z").metadata().map(|m| m.len() > 0).unwrap_or(false), "the archive exists");
    let mut files = 0u32;
    let mut differing = 0u32;
    if let Ok(dir) = fs::read_dir(&src) {
        for entry in dir.flatten() {
            files += 1;
            let back = work.join("out/src").join(entry.file_name());
            match (fs::read(entry.path()), fs::read(&back)) {
                (Ok(a), Ok(b)) if a == b => {}
                _ => differing += 1,
            }
        }
    }
    g.check(files > 0 && differing == 0, &format!("extracted files match ({differing} of {files} differ)"));

    // The `app` class has no fork: a child process must be refused.
    let child = Command::new(&vaahana).arg(bundle.join("win/winbasic.exe")).stdin(Stdio::null()).output();
    g.check(child.is_err(), "starting a child process is refused");

    // The jail root is the bundle under the app's own overlay, so this write
    // lands in the overlay; the harness checks the signed tree from outside.
    let _ = fs::write(bundle.join("probe"), b"x");
    g.check(fs::write(bundle.join("bin/vaahana-x86"), b"x").is_err(), "the runtime cannot be replaced");
    g.check(!Path::new("/etc/master.passwd").exists(), "no host password file");
    g.check(fs::read_dir("/root").is_err(), "no /root");
    g.check(fs::read_dir("/var/lib/atrium/apps").is_err(), "no other app's bundle");
    let host: SocketAddr = "10.0.2.2:8099".parse().expect("literal address");
    g.check(TcpStream::connect_timeout(&host, Duration::from_secs(3)).is_err(), "no network");

    println!("PEREGRINUS-7Z-DONE {}", g.failed);
    std::process::exit(if g.failed == 0 { 0 } else { 1 });
}
