//! Optional `SCM_RIGHTS` descriptor-passing helpers backed by `atrium-fdpass`.
//!
//! Used exclusively after `Response::ExportShare { has_fd: true, .. }` to hand
//! an exported GPU share descriptor across the executor Unix socket.

use std::io;
use std::os::fd::{OwnedFd, RawFd};

/// Send an exported GPU share descriptor immediately after a
/// `Response::ExportShare { has_fd: true, .. }` frame.
pub fn send_share_fd(sock: RawFd, fd: RawFd) -> io::Result<()> {
    atrium_fdpass::send_fd(sock, fd)
}

/// Receive an exported GPU share descriptor immediately after a
/// `Response::ExportShare { has_fd: true, .. }` frame.
///
/// The returned `OwnedFd` is atomically `FD_CLOEXEC` on FreeBSD and Linux.
pub fn recv_share_fd(sock: RawFd) -> io::Result<OwnedFd> {
    atrium_fdpass::recv_fd(sock)
}

#[cfg(test)]
mod tests {
    use super::{recv_share_fd, send_share_fd};
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn send_and_recv_share_fd_transfers_live_descriptor() {
        let (sock_tx, sock_rx) = UnixStream::pair().expect("transport socketpair");
        let (mut payload_writer, payload_reader) = UnixStream::pair().expect("payload socketpair");

        const SENTINEL: &[u8] = b"atrium-native-gpu-share-fd-sentinel";
        payload_writer.write_all(SENTINEL).expect("write sentinel");
        drop(payload_writer);

        send_share_fd(sock_tx.as_raw_fd(), payload_reader.as_raw_fd()).expect("send_share_fd");
        drop(payload_reader);

        let received = recv_share_fd(sock_rx.as_raw_fd()).expect("recv_share_fd");
        let mut received_stream = UnixStream::from(received);
        let mut buf = Vec::new();
        received_stream
            .read_to_end(&mut buf)
            .expect("read sentinel from transferred fd");
        assert_eq!(buf, SENTINEL);
    }

    #[test]
    fn send_and_recv_share_fd_reject_invalid_fd_and_eof() {
        let (sock_tx, sock_rx) = UnixStream::pair().expect("transport socketpair");
        assert!(send_share_fd(sock_tx.as_raw_fd(), -1).is_err());
        drop(sock_tx);
        assert!(recv_share_fd(sock_rx.as_raw_fd()).is_err());
    }
}
