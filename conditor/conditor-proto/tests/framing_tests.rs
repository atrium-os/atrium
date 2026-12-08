use std::os::unix::net::UnixStream;

use aqueduct::{flag, Connection};
use conditor_proto::{
    decode_frame, encode_frame, op, recv_event_or_response, recv_request, recv_response,
    send_event, send_request, send_response, ErrorCode, Event, IncomingFrame, InstallProgress,
    InstallStage, InstallState, Request, Response, CLASS, MAX_FRAME_BYTES,
};

#[test]
fn hostile_and_truncated_frames_are_rejected_without_panic() {
    // Empty bytes
    assert_eq!(
        decode_frame::<Request>(&[]).unwrap_err().code,
        ErrorCode::MalformedFrame
    );

    // Truncated request
    let req = Request::ArmInstall {
        plan_hash: [0x42; 32],
        confirmation_phrase: "ERASE nda0".into(),
    };
    let good = encode_frame(&req).unwrap();
    for cut in 0..good.len() {
        let err = decode_frame::<Request>(&good[..cut]).unwrap_err();
        assert_eq!(err.code, ErrorCode::MalformedFrame);
    }

    // Trailing garbage rejected
    let mut with_tail = good.clone();
    with_tail.push(0x00);
    assert_eq!(
        decode_frame::<Request>(&with_tail).unwrap_err().code,
        ErrorCode::MalformedFrame
    );

    // Oversize frame rejected before decode
    let giant = vec![0xAA; MAX_FRAME_BYTES + 1];
    assert_eq!(
        decode_frame::<Request>(&giant).unwrap_err().code,
        ErrorCode::FrameTooLarge
    );

    // Fuzz-style arbitrary byte patterns never panic
    for seed in 0u8..=255 {
        let garbage = [seed, seed.wrapping_mul(31), 0xFF, 0x80, 0x7F, 0x01, 0x00];
        let _ = decode_frame::<Request>(&garbage);
        let _ = decode_frame::<Response>(&garbage);
        let _ = decode_frame::<Event>(&garbage);
    }
}

#[test]
fn socket_framing_roundtrip_and_hostile_header_checks() {
    let (a, b) = UnixStream::pair().unwrap();
    let mut client = Connection::wrap(a).unwrap();
    let mut server = Connection::wrap(b).unwrap();

    // Valid request / response / event roundtrip
    let req = Request::ProbeHardware;
    send_request(&mut client, &req).unwrap();
    assert_eq!(recv_request(&mut server).unwrap(), req);

    let ev = Event::Progress(InstallProgress {
        stage: InstallStage::PartitionAndFormat,
        stage_index: 2,
        total_stages: 6,
        percent: 33,
        state: InstallState::Running,
        message: "Partitioning nda0".into(),
        log_lines: vec!["gpart create -s gpt nda0".into()],
        error: None,
        recovery_key: None,
    });
    send_event(&mut server, &ev).unwrap();
    assert_eq!(
        recv_event_or_response(&mut client).unwrap(),
        IncomingFrame::Event(ev)
    );

    send_response(&mut server, op::PROBE_HARDWARE, &Response::Ack).unwrap();
    assert_eq!(recv_response(&mut client).unwrap(), Response::Ack);

    // Wrong opcode class rejected
    client
        .send_message(aqueduct::CLASS_ECHO, op::PROBE_HARDWARE, flag::RESPONSE_EXPECTED, &[])
        .unwrap();
    assert_eq!(
        recv_request(&mut server).unwrap_err().code,
        ErrorCode::MalformedFrame
    );

    // Mismatched header opcode vs payload variant rejected
    let payload = encode_frame(&Request::ListDisks).unwrap();
    client
        .send_message(CLASS, op::PROBE_HARDWARE, flag::RESPONSE_EXPECTED, &payload)
        .unwrap();
    assert_eq!(
        recv_request(&mut server).unwrap_err().code,
        ErrorCode::MalformedFrame
    );

    // NUL byte in confirmation phrase rejected
    let bad_req = Request::ArmInstall {
        plan_hash: [0; 32],
        confirmation_phrase: "ERASE\0nda0".into(),
    };
    let bad_payload = encode_frame(&bad_req).unwrap();
    client
        .send_message(CLASS, op::ARM_INSTALL, flag::RESPONSE_EXPECTED, &bad_payload)
        .unwrap();
    assert_eq!(
        recv_request(&mut server).unwrap_err().code,
        ErrorCode::MalformedFrame
    );
}
