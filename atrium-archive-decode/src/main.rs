//! `atrium-archive-decode`: see the library.
fn main() {
    let mut d = atrium_archive_decode::decode::Decoder::default();
    atrium_worker::serve(move |ask, file| d.call(ask, file))
}
