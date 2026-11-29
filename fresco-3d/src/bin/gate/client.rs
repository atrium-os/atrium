//! Private retained-scene protocol used by the signed and native gate clients.
use super::Result;
use aqueduct::{envelope, flag, Header, CLASS_DISPLAY};
use fresco_protocol::{control, encode, SceneNodeSetPayload};
use std::os::unix::net::UnixStream;

pub(super) fn envelope_tx(
    socket: &mut UnixStream,
    op: u16,
    flags: u16,
    payload: &[u8],
) -> Result<()> {
    envelope::write_message(
        socket,
        Header::new(CLASS_DISPLAY, op, flags, payload.len().try_into()?),
        payload,
    )?;
    Ok(())
}

pub(super) fn rpc(
    socket: &mut UnixStream,
    op: u16,
    body: &[u8],
    expect_error: bool,
) -> Result<Vec<u8>> {
    envelope_tx(socket, op, flag::RESPONSE_EXPECTED, body)?;
    let mut buffer = [0_u8; 128];
    let (h, reply) = envelope::read_message(socket, &mut buffer)?;
    let expected_flags = flag::IS_RESPONSE | if expect_error { flag::IS_ERROR } else { 0 };
    if h.opcode_class != CLASS_DISPLAY || h.op != op || h.flags != expected_flags {
        return Err(format!(
            "unexpected reply class={} op={} flags={}",
            h.opcode_class, h.op, h.flags
        )
        .into());
    }
    Ok(reply.to_vec())
}

pub(super) fn set(
    socket: &mut UnixStream,
    node_id: u32,
    op_id: u32,
    params: Vec<u8>,
) -> Result<()> {
    let body = encode(&SceneNodeSetPayload {
        node_id,
        op_id,
        params,
    })?;
    envelope_tx(socket, control::OP_SCENE_NODE_SET, 0, &body)
}

pub(super) fn commit(
    socket: &mut UnixStream,
    handle: &[u8; 24],
    expected: u64,
    denial: Option<&[u8]>,
) -> Result<()> {
    let mut body = handle.to_vec();
    body.extend_from_slice(&expected.to_le_bytes());
    let answer = rpc(socket, control::OP_SCENE_FRAME_END, &body, denial.is_some())?;
    if let Some(expected_error) = denial {
        if answer != expected_error {
            return Err("commit did not receive the expected denial".into());
        }
    } else {
        let version = expected + 1;
        let expected_ack = [version.to_le_bytes(), version.to_le_bytes()].concat();
        if answer != expected_ack {
            return Err(format!("mismatched version/fence ACK, expected {version}").into());
        }
    }
    Ok(())
}
