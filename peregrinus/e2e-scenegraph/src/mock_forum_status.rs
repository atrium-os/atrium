//! Independent opaque-box mock `forum-status.sock` server over `UnixListener`
//! in `tempfile::TempDir`, speaking `forum_ctl::{read_frame, write_frame,
//! encode, decode}` (binary 4-byte LE + postcard).

use std::io;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use forum_ctl::{decode, encode, read_frame, write_frame, FromStatus, ToStatus};
use tempfile::TempDir;

/// Upper bound on recorded `ToStatus` frames.
pub const MAX_RECORDED_STATUS_FRAMES: usize = 4_096;

/// Mode controlling how [`MockForumStatusServer`] treats incoming connections.
#[derive(Debug, Clone)]
pub enum MockForumStatusMode {
    /// Accept persistent stream, record `ToStatus::*`, inject `FromStatus::*`.
    Normal,
    /// Immediately reply with `FromStatus::Denied { message }` and close stream.
    Denied { message: String },
    /// Immediately drop/close stream with zero bytes written.
    ImmediateEof,
}

/// Running mock `forum-status.sock` server.
pub struct MockForumStatusServer {
    _dir: TempDir,
    sock_path: PathBuf,
    recorded: Arc<Mutex<Vec<ToStatus>>>,
    connections: Arc<AtomicUsize>,
    send_tx: mpsc::Sender<FromStatus>,
    drop_client: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockForumStatusServer {
    pub fn spawn(mode: MockForumStatusMode) -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("forum-status.sock");
        let listener = UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let connections = Arc::new(AtomicUsize::new(0));
        let connections_bg = Arc::clone(&connections);
        let drop_client = Arc::new(AtomicBool::new(false));
        let drop_client_bg = Arc::clone(&drop_client);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let (send_tx, send_rx) = mpsc::channel::<FromStatus>();

        let handle = thread::Builder::new()
            .name("mock-forum-status".to_string())
            .spawn(move || {
                run_status_server(
                    listener,
                    mode,
                    recorded_bg,
                    connections_bg,
                    send_rx,
                    drop_client_bg,
                    shutdown_bg,
                );
            })?;

        Ok(Self {
            _dir: dir,
            sock_path,
            recorded,
            connections,
            send_tx,
            drop_client,
            shutdown,
            handle: Some(handle),
        })
    }

    pub fn path(&self) -> &Path {
        &self.sock_path
    }

    /// Inject `FromStatus::AppMenuPicked { menu, index }` to the connected client.
    pub fn inject_picked(&self, menu: u32, index: u32) {
        let _ = self.send_tx.send(FromStatus::AppMenuPicked { menu, index });
    }

    /// Inject `FromStatus::Denied { message }` mid-session.
    pub fn inject_denied(&self, message: impl Into<String>) {
        let _ = self.send_tx.send(FromStatus::Denied {
            message: message.into(),
        });
    }

    /// Force the server to close the active client stream mid-session (`EOF`/`EPIPE`).
    pub fn force_disconnect(&self) {
        self.drop_client.store(true, Ordering::SeqCst);
    }

    /// Total accepted client connections (used to verify persistent single-stream semantics).
    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Bounded wait until at least `min_count` client connections have been accepted.
    pub fn wait_for_connections(&self, min_count: usize, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        loop {
            let count = self.connection_count();
            if count >= min_count || Instant::now() >= deadline {
                return count;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Snapshot all recorded `ToStatus` messages.
    pub fn recorded(&self) -> Vec<ToStatus> {
        self.recorded
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Bounded wait until at least `min_count` `ToStatus` frames have been recorded.
    pub fn wait_for_recorded(&self, min_count: usize, timeout: Duration) -> Vec<ToStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let items = self.recorded();
            if items.len() >= min_count || Instant::now() >= deadline {
                return items;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for MockForumStatusServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_status_server(
    listener: UnixListener,
    mode: MockForumStatusMode,
    recorded: Arc<Mutex<Vec<ToStatus>>>,
    connections: Arc<AtomicUsize>,
    send_rx: mpsc::Receiver<FromStatus>,
    drop_client: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Relaxed) {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(_) => break,
        };
        connections.fetch_add(1, Ordering::SeqCst);

        match &mode {
            MockForumStatusMode::ImmediateEof => {
                drop(stream);
            }
            MockForumStatusMode::Denied { message } => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                if let Ok(bytes) = encode(&FromStatus::Denied {
                    message: message.clone(),
                }) {
                    let _ = write_frame(&mut stream, &bytes);
                }
                drop(stream);
            }
            MockForumStatusMode::Normal => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(10)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                // Consume `drop_client` only when honoring a disconnect so a
                // `force_disconnect()` issued while the client is queued in the
                // listen backlog is honored immediately upon `accept()`.
                'client: while !shutdown.load(Ordering::Relaxed)
                    && !drop_client.swap(false, Ordering::SeqCst)
                {
                    while let Ok(msg) = send_rx.try_recv() {
                        if let Ok(bytes) = encode(&msg) {
                            if write_frame(&mut stream, &bytes).is_err() {
                                break 'client;
                            }
                        }
                    }
                    match read_frame(&mut stream) {
                        Ok(frame) => {
                            if let Ok(parsed) = decode::<ToStatus>(&frame) {
                                if let Ok(mut guard) = recorded.lock() {
                                    if guard.len() < MAX_RECORDED_STATUS_FRAMES {
                                        guard.push(parsed);
                                    }
                                }
                            }
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::TimedOut
                                || e.kind() == io::ErrorKind::WouldBlock =>
                        {
                            continue;
                        }
                        Err(_) => break 'client,
                    }
                }
                drop(stream);
            }
        }
    }
}
