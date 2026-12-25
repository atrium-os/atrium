//! What portcullisd answers a caller that asks for the GPU broker's doors,
//! for the gate's positive controls: only the broker's own account, in the
//! broker's own jail, and one at a time, is given them.
//!
//!     gpu_doors_probe            ask, print `doors N` or `refused: WHY`, exit 0
//!
//! Started under the name `doorstop` it asks nothing and stays for five
//! minutes: an app that has a door and never uses it, for the gate to look
//! at while the broker is restarted.

use std::os::unix::net::UnixStream;
use std::time::Duration;

use portcullis_ipc::{read_response_bounded, round_trip, write_request, Request, Response};

fn main() {
    let name = std::env::args().next().unwrap_or_default();
    if name.rsplit('/').next() == Some("doorstop") {
        println!("doorstop: here");
        std::thread::sleep(Duration::from_secs(300));
        return;
    }
    match ask() {
        Ok(answer) => println!("{answer}"),
        Err(e) => {
            println!("failed: {e}");
            std::process::exit(1);
        }
    }
}

fn ask() -> std::io::Result<String> {
    let path = portcullis_ipc::resolve_socket_path()
        .ok_or_else(|| std::io::Error::other("portcullisd's socket is not there"))?;
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    match round_trip(&mut s, &Request::Hello { version: portcullis_ipc::PROTO_VERSION })? {
        Response::Hello { .. } => {}
        other => return Err(std::io::Error::other(format!("hello: {other:?}"))),
    }
    write_request(&mut s, &Request::Doors { service: aqueduct_gpu_host::broker::DOOR_SERVICE.into() })?;
    Ok(match read_response_bounded(&mut s, 512)? {
        Response::Doors { count } => format!("doors {count}"),
        Response::Error { message } => format!("refused: {message}"),
        other => format!("unexpected: {other:?}"),
    })
}
