//! Exercise the split broker's request/teardown paths with its actual
//! renderer channel and slots and an in-process receiver for link records.
use super::super::{Proc, Win};
use super::*;
use fresco_split::chan::{Chan, Recv};
use std::os::fd::AsRawFd;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

fn recv(c: &Chan) -> Msg {
    let mut p = libc::pollfd {
        fd: c.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: p is one valid pollfd borrowing c for the duration of poll.
    assert_eq!(unsafe { libc::poll(&mut p, 1, 1000) }, 1);
    match c.recv().unwrap() {
        Recv::Msg(m, _) => m,
        _ => panic!("expected a split record"),
    }
}

#[test]
fn destroy_reuse_reconnect_failed_send_and_reap_complete_original_wants() {
    let fe = fresco_render_core::record::frontend();
    let b = Broker::from_env(
        fe.compositor_arc().clone(),
        crate::redraw::RedrawSignal::new(),
        (160, 100, 60000),
        true,
        false,
    )
    .unwrap();
    let (tx, rx) = mpsc::sync_channel(40);
    b.fen.lock().unwrap().tx = Some(tx);
    let (ours, peer) = Chan::pair().unwrap();
    let (proc_sock, _hold) = UnixStream::pair().unwrap();
    let r = Arc::new(Renderer {
        client_id: crate::socket_server::alloc_client_id().unwrap(),
        handle: 99,
        opener: None,
        origins: Default::default(),
        chan: ours,
        drag_formats: Default::default(),
        gone: AtomicBool::new(false),
        wins: Default::default(),
        videos: Default::default(),
        stream: Default::default(),
        proc_: Mutex::new(Proc::Jail {
            name: "fixture".into(),
            sock: proc_sock,
            exited: Arc::new(AtomicBool::new(true)),
        }),
    });
    b.renderers.lock().unwrap().insert(r.client_id, r.clone());
    let open = |local| {
        let global = b
            .comp
            .lock()
            .unwrap()
            .create(u32::from(r.client_id), (4, 4));
        r.wins.lock().unwrap().insert(
            local,
            Win {
                global,
                slots: [Shm::create(4096).unwrap(), Shm::create(4096).unwrap()],
                told: (4, 4),
            },
        );
        u32::from(global)
    };
    let request = |global, wire| {
        b.want(global, wire, None, 0).unwrap();
        let Msg::StreamWant { ticket, .. } = recv(&peer) else {
            panic!("missing renderer Want")
        };
        ticket
    };
    let end = |global, ticket, expected| {
        let Rec::End {
            window,
            ticket: got,
            now,
        } = rx.recv_timeout(Duration::from_secs(1)).unwrap()
        else {
            panic!("missing terminal End")
        };
        assert_eq!((window, got, now), (global, ticket, expected));
    };
    let record = |msg| b.record(&r, 1000, msg, None).unwrap();
    let parent = open(7);
    let child = open(9);
    b.set_remote(true);
    assert!(matches!(recv(&peer), Msg::Remote { on: true, .. }));
    let first = request(child, 62);
    let live = request(parent, 63);
    record(Msg::WindowDestroy { window: 9 });
    end(child, 62, None);
    let replacement = open(9);
    let next = request(replacement, 62); // both public ticket and renderer-local id reused
    record(Msg::StreamData {
        window: 9,
        ticket: first,
        slot: 1,
        len: 1,
    });
    assert!(matches!(recv(&peer), Msg::StreamDone { slot: 1 }));
    record(Msg::StreamEnd {
        window: 9,
        ticket: first,
        now: Some((8, 1)),
    });
    assert!(rx.try_recv().is_err());
    record(Msg::StreamEnd {
        window: 7,
        ticket: live,
        now: Some((8, 4)),
    });
    end(parent, 63, Some((8, 4)));

    b.set_remote(false);
    end(replacement, 62, None);
    assert!(matches!(recv(&peer), Msg::Remote { on: false, .. }));
    b.set_remote(true);
    assert!(matches!(recv(&peer), Msg::Remote { on: true, .. }));
    let own = request(replacement, 62);
    record(Msg::StreamData {
        window: 9,
        ticket: next,
        slot: 0,
        len: 1,
    });
    record(Msg::StreamEnd {
        window: 9,
        ticket: next,
        now: Some((8, 1)),
    });
    assert!(rx.try_recv().is_err());
    record(Msg::StreamData {
        window: 9,
        ticket: own,
        slot: 1,
        len: 2,
    });
    assert!(matches!(recv(&peer), Msg::StreamDone { slot: 1 })); // no credit against old slot 0
    assert!(
        matches!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), Rec::Data {window, ticket:62, bytes} if window == replacement && bytes == [0,0])
    );

    peer.shutdown();
    b.want(parent, 64, None, 0).unwrap();
    end(parent, 64, None);
    // Pause a new Want between link admission and renderer registration,
    // then reap before either thread can acquire the renderer stream.
    let hold = r.stream.lock().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let want = {
        let b = b.clone();
        std::thread::spawn(move || b.want(parent, 65, None, 0))
    };
    while !b.fen.lock().unwrap().pending.contains_key(&65) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let reap = {
        let (b, r) = (b.clone(), r.clone());
        std::thread::spawn(move || b.reap(&r, &Default::default()))
    };
    while !r.gone.load(std::sync::atomic::Ordering::Relaxed) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    drop(hold);
    let mut closed = Vec::new();
    for _ in 0..2 {
        let Rec::End {
            window,
            ticket,
            now: None,
        } = rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected disappearance");
        };
        closed.push((ticket, window));
    }
    closed.sort_unstable();
    assert_eq!(closed, [(62, replacement), (65, parent)]);
    want.join().unwrap().unwrap();
    reap.join().unwrap();
    assert!(rx.try_recv().is_err());
    assert!(b.fen.lock().unwrap().pending.is_empty());
}
