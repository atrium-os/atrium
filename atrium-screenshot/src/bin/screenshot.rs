//! screenshot: a picture of the screen from a workspace's terminal
//! (docs/spec/screenshot.md §6). Forum shows its overlay; nothing is taken
//! until the person presses Take there. The PNG is written in the
//! workspace.
//!
//!   screenshot [-o FILE.png] [--force] [--json]
//!
//! Exit 0 with the picture written, 1 when the person cancels or doesn't
//! answer in 60 s, or Forum refuses, 2 for a usage error.

use std::io::Write;
use std::time::Duration;

use atrium_screenshot::cli::{self, Got};
use forum_ctl::{CaptureMode, ToCapture};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match cli::parse(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("screenshot: {e}");
            std::process::exit(2);
        }
    };
    let fail = |e: String| -> ! {
        eprintln!("screenshot: {e}");
        std::process::exit(1)
    };
    let path = forum_ctl::capture_socket_path();
    let mut s = std::os::unix::net::UnixStream::connect(&path).unwrap_or_else(|e| {
        // The socket's folder is mounted only into a workspace with
        // screenshots on; a named socket is a dev run.
        let mounted = std::path::Path::new("/atrium/sockets/forum-capture").is_dir() || std::env::var_os("FORUM_CAPTURE_SOCKET").is_some();
        fail(cli::unreachable(mounted, &e))
    });
    // Forum gives up on the person after 60 s; a little longer here.
    let wait = Some(Duration::from_secs(forum_ctl::CAPTURE_ASK_SECS + 15));
    if s.set_read_timeout(wait).is_err() || s.set_write_timeout(Some(Duration::from_secs(5))).is_err() {
        fail("couldn't set a time limit".into());
    }
    let ask = forum_ctl::encode(&ToCapture::Ask { mode: CaptureMode::Screen }).unwrap_or_else(|e| fail(e.to_string()));
    forum_ctl::write_frame(&mut s, &ask).unwrap_or_else(|e| fail(format!("Forum: {e}")));
    eprintln!("screenshot: choose what to take on the screen, then press Take");
    let (width, height, file) = match cli::answer(&mut s).unwrap_or_else(|e| fail(e)) {
        Got::Picture { width, height, file } => (width, height, file),
        Got::Cancelled => fail("cancelled".into()),
        Got::Denied(why) => fail(why),
    };
    let png = cli::png_of(&file, width, height).unwrap_or_else(|r| fail(r.words()));
    drop(file);
    let out = a.out.unwrap_or_else(|| atrium_screenshot::name_now().into());
    cli::write_png(&out, &png, a.force).unwrap_or_else(|e| fail(format!("{}: {e}", out.display())));
    let mut o = std::io::stdout().lock();
    let shown = out.display().to_string();
    let _ = if a.json {
        let esc: String = shown.chars().flat_map(|c| match c {
            '"' => vec!['\\', '"'],
            '\\' => vec!['\\', '\\'],
            c if (c as u32) < 0x20 => format!("\\u{:04x}", c as u32).chars().collect(),
            c => vec![c],
        }).collect();
        writeln!(o, "{{\"width\":{width},\"height\":{height},\"bytes\":{},\"path\":\"{esc}\"}}", png.len())
    } else {
        writeln!(o, "{shown}: {width} × {height}")
    };
}
