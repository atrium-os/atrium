use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use forum_ctl::{
    decode, encode, read_frame, write_frame, AppMenuSection as ForumAppMenuSection, FromStatus,
    StatusEntry, StatusValue, ToStatus, APP_MENU_MAX_ITEMS, APP_MENU_MAX_MENUS, APP_MENU_MAX_TITLE,
    MAX_FRAME, STATUS_MAX_LABEL,
};
use peregrinus_bridge::ForumMenuClient;
use peregrinus_wire::{AppMenuItem, AppMenuMessage, AppMenuSection};

const IO_TIMEOUT: Duration = Duration::from_secs(2);

fn poll_until_count(client: &mut ForumMenuClient, expected: usize) -> Vec<(u32, u32)> {
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut out = Vec::new();
    while out.len() < expected && Instant::now() < deadline {
        let batch = client.poll_picked().expect("poll_picked");
        out.extend(batch);
        if out.len() < expected {
            thread::sleep(Duration::from_millis(5));
        }
    }
    out
}

fn poll_until_unavailable(client: &mut ForumMenuClient) -> io::Result<Vec<(u32, u32)>> {
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut picks = Vec::new();
    while client.is_available() && Instant::now() < deadline {
        let batch = client.poll_picked()?;
        picks.extend(batch);
        if client.is_available() {
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(picks)
}

#[test]
fn missing_and_non_socket_paths_return_none() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.sock");
    assert!(ForumMenuClient::try_connect_path(&missing).is_none());

    let regular_file = dir.path().join("not_a_socket");
    std::fs::write(&regular_file, b"hello").unwrap();
    assert!(ForumMenuClient::try_connect_path(&regular_file).is_none());
}

#[test]
fn roundtrip_set_app_menu_all_item_kinds_clear_and_picks() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();

        let frame1 = read_frame(&mut stream).unwrap();
        let msg1: ToStatus = decode(&frame1).unwrap();
        assert_eq!(
            msg1,
            ToStatus::SetAppMenu {
                app_name: "AkelPad".into(),
                menus: vec![
                    ForumAppMenuSection {
                        title: "File".into(),
                        items: vec![
                            StatusEntry::Action {
                                label: "New".into(),
                                enabled: true,
                            },
                            StatusEntry::Action {
                                label: "Save".into(),
                                enabled: false,
                            },
                            StatusEntry::Separator,
                            StatusEntry::Check {
                                label: "Word Wrap".into(),
                                on: true,
                                enabled: true,
                            },
                            StatusEntry::Check {
                                label: "Read Only".into(),
                                on: false,
                                enabled: false,
                            },
                        ],
                    },
                    ForumAppMenuSection {
                        title: "Encoding".into(),
                        items: vec![
                            StatusEntry::Radio {
                                label: "UTF-8".into(),
                                on: true,
                                enabled: true,
                            },
                            StatusEntry::Radio {
                                label: "UTF-16".into(),
                                on: false,
                                enabled: true,
                            },
                        ],
                    },
                ],
            }
        );

        for (menu, index) in [(0, 0), (0, 3), (1, 1)] {
            let bytes = encode(&FromStatus::AppMenuPicked { menu, index }).unwrap();
            write_frame(&mut stream, &bytes).unwrap();
        }

        let frame2 = read_frame(&mut stream).unwrap();
        let msg2: ToStatus = decode(&frame2).unwrap();
        assert_eq!(msg2, ToStatus::ClearAppMenu);

        let frame3 = read_frame(&mut stream).unwrap();
        let msg3: ToStatus = decode(&frame3).unwrap();
        assert_eq!(msg3, ToStatus::ClearAppMenu);
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
    assert!(client.is_available());

    let msg = AppMenuMessage {
        window: 7,
        app_name: "AkelPad".into(),
        sections: vec![
            AppMenuSection {
                title: "File".into(),
                items: vec![
                    AppMenuItem::Action {
                        label: "New".into(),
                        enabled: true,
                    },
                    AppMenuItem::Action {
                        label: "Save".into(),
                        enabled: false,
                    },
                    AppMenuItem::Separator,
                    AppMenuItem::Check {
                        label: "Word Wrap".into(),
                        enabled: true,
                        checked: true,
                    },
                    AppMenuItem::Check {
                        label: "Read Only".into(),
                        enabled: false,
                        checked: false,
                    },
                ],
            },
            AppMenuSection {
                title: "Encoding".into(),
                items: vec![
                    AppMenuItem::Radio {
                        label: "UTF-8".into(),
                        enabled: true,
                        checked: true,
                    },
                    AppMenuItem::Radio {
                        label: "UTF-16".into(),
                        enabled: true,
                        checked: false,
                    },
                ],
            },
        ],
    };
    client.set_app_menu(&msg).unwrap();

    let picks = poll_until_count(&mut client, 3);
    assert_eq!(picks, vec![(0, 0), (0, 3), (1, 1)]);
    // Subsequent poll must be non-blocking and empty.
    assert_eq!(client.poll_picked().unwrap(), Vec::new());
    assert!(client.is_available());

    // Explicit clear_app_menu sends ToStatus::ClearAppMenu.
    client.clear_app_menu().unwrap();

    // Empty sections in set_app_menu also sends ToStatus::ClearAppMenu.
    client
        .set_app_menu(&AppMenuMessage {
            window: 7,
            app_name: "AkelPad".into(),
            sections: Vec::new(),
        })
        .unwrap();

    server.join().unwrap();
}

#[test]
fn bounds_utf8_truncation_and_control_char_sanitization() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();

        let frame1 = read_frame(&mut stream).unwrap();
        let msg1: ToStatus = decode(&frame1).unwrap();
        let frame2 = read_frame(&mut stream).unwrap();
        let msg2: ToStatus = decode(&frame2).unwrap();
        (msg1, msg2)
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");

    // 10 sections (> APP_MENU_MAX_MENUS = 8), including one control-only title inside the first 8.
    let mut sections = Vec::new();
    for i in 0..10usize {
        if i == 2 {
            sections.push(AppMenuSection {
                title: "\x07\n\r\0\x1b".into(),
                items: vec![AppMenuItem::Action {
                    label: "Ignored".into(),
                    enabled: true,
                }],
            });
            continue;
        }
        let mut items = Vec::new();
        for j in 0..(APP_MENU_MAX_ITEMS + 5) {
            let long_label = format!(
                "\x07Op\0en…é日本語_{j}_{}",
                "語".repeat(STATUS_MAX_LABEL + 10)
            );
            items.push(AppMenuItem::Action {
                label: long_label,
                enabled: j % 2 == 0,
            });
        }
        sections.push(AppMenuSection {
            title: format!("\x07Séc_{i}_{}", "é".repeat(APP_MENU_MAX_TITLE + 10)),
            items,
        });
    }

    client
        .set_app_menu(&AppMenuMessage {
            window: 1,
            app_name: format!("\x00App\nName…{}", "漢".repeat(APP_MENU_MAX_TITLE + 8)),
            sections,
        })
        .unwrap();

    // All sections have control-only titles -> translates to ClearAppMenu.
    client
        .set_app_menu(&AppMenuMessage {
            window: 1,
            app_name: "App".into(),
            sections: vec![AppMenuSection {
                title: "\x00\x07\n\t".into(),
                items: vec![AppMenuItem::Separator],
            }],
        })
        .unwrap();

    let (msg1, msg2) = server.join().unwrap();
    match msg1 {
        ToStatus::SetAppMenu { app_name, menus } => {
            assert_eq!(app_name.chars().count(), APP_MENU_MAX_TITLE);
            assert!(app_name.chars().all(|c| !c.is_control()));
            assert!(app_name.starts_with("AppName…"));

            // First 8 sections taken before filtering; section index 2 had control-only title -> 7 remain.
            assert_eq!(menus.len(), APP_MENU_MAX_MENUS - 1);
            for sec in &menus {
                assert!(!sec.title.is_empty());
                assert!(sec.title.chars().count() <= APP_MENU_MAX_TITLE);
                assert!(sec.title.chars().all(|c| !c.is_control()));
                assert_eq!(sec.items.len(), APP_MENU_MAX_ITEMS);
                for item in &sec.items {
                    if let StatusEntry::Action { label, .. } = item {
                        assert_eq!(label.chars().count(), STATUS_MAX_LABEL);
                        assert!(label.chars().all(|c| !c.is_control()));
                        assert!(label.starts_with("Open…é日本語_"));
                    } else {
                        panic!("expected Action item, got {item:?}");
                    }
                }
            }
        }
        other => panic!("expected SetAppMenu, got {other:?}"),
    }
    assert_eq!(msg2, ToStatus::ClearAppMenu);
}

#[test]
fn partial_fragmented_reads_preserve_bytes_across_polls() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (tx_step, rx_step) = mpsc::channel::<()>();
    let (tx_sent, rx_sent) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();

        let payload = encode(&FromStatus::AppMenuPicked { menu: 2, index: 5 }).unwrap();
        let len_bytes = u32::try_from(payload.len()).unwrap().to_le_bytes();

        // Chunk 1: 1 byte of length header.
        stream.write_all(&len_bytes[..1]).unwrap();
        stream.flush().unwrap();
        tx_sent.send(()).unwrap();
        rx_step.recv_timeout(IO_TIMEOUT).unwrap();

        // Chunk 2: remaining 3 bytes of header + 1 byte of body.
        stream.write_all(&len_bytes[1..]).unwrap();
        stream.write_all(&payload[..1]).unwrap();
        stream.flush().unwrap();
        tx_sent.send(()).unwrap();
        rx_step.recv_timeout(IO_TIMEOUT).unwrap();

        // Chunk 3: remainder of body.
        stream.write_all(&payload[1..]).unwrap();
        stream.flush().unwrap();
        tx_sent.send(()).unwrap();
        rx_step.recv_timeout(IO_TIMEOUT).unwrap();

        // Subsequent complete frame verifies parser state reset cleanly.
        let payload2 = encode(&FromStatus::AppMenuPicked { menu: 4, index: 9 }).unwrap();
        write_frame(&mut stream, &payload2).unwrap();
        tx_sent.send(()).unwrap();
        rx_step.recv_timeout(IO_TIMEOUT).unwrap();
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");

    // Wait for chunk 1 (1B header).
    rx_sent.recv_timeout(IO_TIMEOUT).unwrap();
    assert_eq!(client.poll_picked().unwrap(), Vec::new());
    assert!(client.is_available());
    tx_step.send(()).unwrap();

    // Wait for chunk 2 (3B header + 1B body).
    rx_sent.recv_timeout(IO_TIMEOUT).unwrap();
    assert_eq!(client.poll_picked().unwrap(), Vec::new());
    assert!(client.is_available());
    tx_step.send(()).unwrap();

    // Wait for chunk 3 (rest of body).
    rx_sent.recv_timeout(IO_TIMEOUT).unwrap();
    assert_eq!(poll_until_count(&mut client, 1), vec![(2, 5)]);
    assert!(client.is_available());
    tx_step.send(()).unwrap();

    // Wait for second complete frame.
    rx_sent.recv_timeout(IO_TIMEOUT).unwrap();
    assert_eq!(poll_until_count(&mut client, 1), vec![(4, 9)]);
    assert!(client.is_available());
    tx_step.send(()).unwrap();

    server.join().unwrap();
}

#[test]
fn bounded_drain_caps_frames_per_poll_and_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (tx_done, rx_done) = mpsc::channel::<()>();
    let (tx_release, rx_release) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        for i in 0..100u32 {
            let bytes = encode(&FromStatus::AppMenuPicked { menu: 1, index: i }).unwrap();
            write_frame(&mut stream, &bytes).unwrap();
        }
        tx_done.send(()).unwrap();
        rx_release.recv_timeout(IO_TIMEOUT).unwrap();
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
    rx_done.recv_timeout(IO_TIMEOUT).unwrap();

    // First poll is capped at MAX_FRAMES_PER_POLL (64).
    let first = client.poll_picked().unwrap();
    assert!(
        !first.is_empty() && first.len() <= 64,
        "expected 1..=64 picks in first bounded drain, got {}",
        first.len()
    );
    let mut all = first;
    let remaining = poll_until_count(&mut client, 100 - all.len());
    all.extend(remaining);

    let expected: Vec<(u32, u32)> = (0..100u32).map(|i| (1, i)).collect();
    assert_eq!(all, expected);
    assert!(client.is_available());

    tx_release.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn non_menu_from_status_variants_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (tx_release, rx_release) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let events = [
            FromStatus::Picked { index: 1 },
            FromStatus::Slid {
                index: 2,
                value: 0.5,
            },
            FromStatus::Changed {
                id: 3,
                value: StatusValue::Pressed,
            },
            FromStatus::OpenPanel {
                token: [0xAB; 16],
                width: 240,
                height: 180,
            },
            FromStatus::AppMenuPicked { menu: 3, index: 7 },
        ];
        for ev in &events {
            let bytes = encode(ev).unwrap();
            write_frame(&mut stream, &bytes).unwrap();
        }
        rx_release.recv_timeout(IO_TIMEOUT).unwrap();
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
    let picks = poll_until_count(&mut client, 1);
    assert_eq!(picks, vec![(3, 7)]);
    assert!(client.is_available());

    tx_release.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn server_denied_marks_unavailable_and_blocks_further_writes() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let denied = encode(&FromStatus::Denied {
            message: "not a launched app".into(),
        })
        .unwrap();
        write_frame(&mut stream, &denied).unwrap();
        // Mirror forum-wm: drop socket immediately after sending Denied.
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
    let picks = poll_until_unavailable(&mut client).unwrap();
    assert!(picks.is_empty());
    assert!(!client.is_available());

    // Repeated poll_picked returns Ok(vec![]) cleanly.
    assert_eq!(client.poll_picked().unwrap(), Vec::new());

    // Subsequent writes fail with NotConnected.
    let err_set = client
        .set_app_menu(&AppMenuMessage {
            window: 1,
            app_name: "App".into(),
            sections: vec![AppMenuSection {
                title: "File".into(),
                items: vec![AppMenuItem::Action {
                    label: "Open".into(),
                    enabled: true,
                }],
            }],
        })
        .unwrap_err();
    assert_eq!(err_set.kind(), io::ErrorKind::NotConnected);

    let err_clear = client.clear_app_menu().unwrap_err();
    assert_eq!(err_clear.kind(), io::ErrorKind::NotConnected);

    server.join().unwrap();
}

#[test]
fn clean_server_eof_marks_unavailable_and_drop_closes_peer() {
    // (a) Server sends one AppMenuPicked then cleanly closes socket.
    {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("s1.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
            let bytes = encode(&FromStatus::AppMenuPicked { menu: 0, index: 2 }).unwrap();
            write_frame(&mut stream, &bytes).unwrap();
        });

        let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
        let picks = poll_until_unavailable(&mut client).unwrap();
        assert_eq!(picks, vec![(0, 2)]);
        assert!(!client.is_available());
        assert_eq!(
            client.clear_app_menu().unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        server.join().unwrap();
    }

    // (b) Dropping live ForumMenuClient causes server read_frame to observe EOF immediately.
    {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("s2.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (tx_accepted, rx_accepted) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            tx_accepted.send(()).unwrap();
            read_frame(&mut stream).unwrap_err().kind()
        });

        let client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
        rx_accepted.recv_timeout(IO_TIMEOUT).unwrap();
        drop(client);

        let kind = server.join().unwrap();
        assert_eq!(kind, io::ErrorKind::UnexpectedEof);
    }
}

#[test]
fn hostile_frames_zero_oversized_corrupt_trailing_and_truncated() {
    let run_case = |raw_bytes: Vec<u8>, expected_kind: io::ErrorKind| {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("h.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
            stream.write_all(&raw_bytes).unwrap();
            stream.flush().unwrap();
        });

        let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
        let deadline = Instant::now() + IO_TIMEOUT;
        let err = loop {
            match client.poll_picked() {
                Err(e) => break e,
                Ok(_) if Instant::now() < deadline => {
                    assert!(
                        client.is_available(),
                        "expected error {expected_kind:?}, but client went unavailable cleanly"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(v) => panic!("expected error {expected_kind:?}, got Ok({v:?})"),
            }
        };
        assert_eq!(err.kind(), expected_kind);
        assert!(!client.is_available());
        server.join().unwrap();
    };

    // (a) Zero-length frame prefix.
    run_case(0u32.to_le_bytes().to_vec(), io::ErrorKind::InvalidData);

    // (b) Oversized length prefixes (MAX_FRAME + 1 and u32::MAX) rejected without OOM.
    let over = u32::try_from(MAX_FRAME + 1).unwrap();
    run_case(over.to_le_bytes().to_vec(), io::ErrorKind::InvalidData);
    run_case(u32::MAX.to_le_bytes().to_vec(), io::ErrorKind::InvalidData);

    // (c) Corrupt postcard body.
    let mut corrupt = 4u32.to_le_bytes().to_vec();
    corrupt.extend_from_slice(&[0xFF; 4]);
    run_case(corrupt, io::ErrorKind::InvalidData);

    // (d) Valid AppMenuPicked with 1 trailing byte.
    let mut trailing_payload =
        encode(&FromStatus::AppMenuPicked { menu: 0, index: 1 }).unwrap();
    trailing_payload.push(0x42);
    let mut trailing = u32::try_from(trailing_payload.len())
        .unwrap()
        .to_le_bytes()
        .to_vec();
    trailing.extend_from_slice(&trailing_payload);
    run_case(trailing, io::ErrorKind::InvalidData);

    // (e) Truncated 2-byte header + EOF, and truncated body + EOF.
    run_case(vec![0x04, 0x00], io::ErrorKind::UnexpectedEof);
    let mut trunc_body = 10u32.to_le_bytes().to_vec();
    trunc_body.extend_from_slice(&[0x01, 0x02, 0x03]);
    run_case(trunc_body, io::ErrorKind::UnexpectedEof);
}

#[test]
fn write_to_closed_peer_marks_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("c.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (tx_closed, rx_closed) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
        tx_closed.send(()).unwrap();
    });

    let mut client = ForumMenuClient::try_connect_path(&sock_path).expect("connect");
    rx_closed.recv_timeout(IO_TIMEOUT).unwrap();
    server.join().unwrap();

    let msg = AppMenuMessage {
        window: 1,
        app_name: "App".into(),
        sections: vec![AppMenuSection {
            title: "File".into(),
            items: vec![AppMenuItem::Action {
                label: "Quit".into(),
                enabled: true,
            }],
        }],
    };

    // Kernel may buffer the first write transiently on some platforms; retry briefly.
    let mut saw_err = false;
    for _ in 0..8 {
        if client.set_app_menu(&msg).is_err() {
            saw_err = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_err, "expected write error on closed peer socket");
    assert!(!client.is_available());
}
