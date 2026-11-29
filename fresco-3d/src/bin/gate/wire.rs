//! Independently parse both socket byte streams and reconcile every record
//! with the worker's directional counters, including rejections and ACKs.
use super::Result;
use aqueduct::{envelope, flag, CLASS_DISPLAY, HEADER_LEN};
use fresco_3d::{CAMERA, ENVIRONMENT, HELLO, MAX_RECORD, SURFACE};
use fresco_protocol::{
    control::{OP_SCENE_FRAME_END as COMMIT, OP_SCENE_NODE_SET as SET},
    scene_ops::ATRIUM_CORE_MESH as MESH,
    SceneNodeSetPayload,
};
use std::{fmt::Write as _, fs, io::Read, path::Path};

pub fn read_bounded(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(format!("oversized {}", path.display()).into());
    }
    Ok(bytes)
}

pub(super) struct Streams {
    requests: Vec<u8>,
    replies: Vec<u8>,
    input_index: usize,
    output_index: usize,
    rows: String,
}

impl Streams {
    pub(super) fn hello(dir: &Path) -> Result<(Self, [u8; 24])> {
        let mut streams = Streams {
            requests: read_bounded(&dir.join("requests.aq"), 64 * 1024)?,
            replies: read_bounded(&dir.join("replies.aq"), 4 * 1024)?,
            input_index: 0,
            output_index: 0,
            rows: "direction\top\tbytes\tversion\tmesh_bytes\n".into(),
        };
        if !streams
            .take(true, HELLO, flag::RESPONSE_EXPECTED, 0)?
            .is_empty()
        {
            return Err("unexpected HELLO body".into());
        }
        let own: [u8; 24] = streams
            .take(false, HELLO, flag::IS_RESPONSE, 0)?
            .try_into()
            .map_err(|_| "invalid HELLO reply size")?;
        Ok((streams, own))
    }

    pub(super) fn input_bytes(&self) -> usize {
        self.input_index
    }

    pub(super) fn finish(self, dir: &Path, role: &str) -> Result<()> {
        if self.input_index != self.requests.len() || self.output_index != self.replies.len() {
            return Err("unexpected trailing traffic".into());
        }
        let logged = read_bounded(&dir.join("receiver.tsv"), 64 * 1024)?;
        if logged != self.rows.as_bytes() {
            return Err(format!(
                "{role} receiver.tsv disagreed with raw envelopes; expected\n{}",
                self.rows
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn commit(&mut self, own: &[u8; 24], version: u64) -> Result<(usize, usize)> {
        let body = self.take(true, COMMIT, flag::RESPONSE_EXPECTED, version)?;
        if body != [&own[..], &version.to_le_bytes()].concat() {
            return Err("incorrect commit handle/version".into());
        }
        let next = version + 1;
        let ack = self.take(false, COMMIT, flag::IS_RESPONSE, next)?;
        if ack != [next.to_le_bytes(), next.to_le_bytes()].concat() {
            return Err("incorrect version/fence ACK".into());
        }
        let commit = body.len() + HEADER_LEN;
        let reply = ack.len() + HEADER_LEN;
        Ok((commit, reply))
    }

    pub(super) fn take(
        &mut self,
        input: bool,
        op: u16,
        flags: u16,
        version: u64,
    ) -> Result<Vec<u8>> {
        let (data, i, dir) = if input {
            (&self.requests, &mut self.input_index, "in")
        } else {
            (&self.replies, &mut self.output_index, "out")
        };
        let tail = data.get(*i..).ok_or("invalid record offset")?;
        let mut reader = tail;
        let mut buf = [0_u8; MAX_RECORD];
        let (h, body) = envelope::read_message(&mut reader, &mut buf)?;
        if h.opcode_class != CLASS_DISPLAY || h.op != op || h.flags != flags {
            return Err(format!("unexpected {dir} envelope at {i}: {h:?}").into());
        }
        let bytes = tail.len() - reader.len();
        if bytes != HEADER_LEN + body.len() {
            return Err("inconsistent envelope size".into());
        }
        *i += bytes;
        let mut mesh_bytes = 0;
        if input && op == SET {
            let node = fresco_3d::decode_set(body)?;
            if node.op_id == MESH {
                mesh_bytes = node.params.len();
            }
        }
        writeln!(
            &mut self.rows,
            "{dir}\t{op}\t{bytes}\t{version}\t{mesh_bytes}"
        )?;
        Ok(body.to_vec())
    }
}

#[derive(PartialEq)]
pub struct Trace {
    pub own: [u8; 24],
    pub foreign: Option<[u8; 24]>,
}

pub fn verify(dir: &Path, role: &str, report: &mut String) -> Result<Trace> {
    let (mut streams, own) = Streams::hello(dir)?;
    writeln!(
        report,
        "{role} setup app_to_worker={} worker_to_app={} async=0",
        streams.input_index, streams.output_index
    )?;
    let start = streams.input_index;
    for (id, op) in [
        (1, MESH),
        (3, SURFACE),
        (2, MESH),
        (4, SURFACE),
        (5, ENVIRONMENT),
        (6, CAMERA),
    ] {
        let node: SceneNodeSetPayload = fresco_3d::decode_set(&streams.take(true, SET, 0, 0)?)?;
        if node.node_id != id || node.op_id != op {
            return Err(format!("{role} initial node id/kind mismatch").into());
        }
    }
    let nodes_bytes = streams.input_index - start;
    let mut foreign = None;
    for version in 0_u64..=2 {
        if role == "A" && version == 1 {
            let body = streams.take(true, COMMIT, flag::RESPONSE_EXPECTED, 1)?;
            let (raw, expected) = body.split_at_checked(24).ok_or("short negative canary")?;
            let target: [u8; 24] = raw.try_into()?;
            if expected != 1_u64.to_le_bytes() || target == own {
                return Err("invalid foreign canary".into());
            }
            foreign = Some(target);
            let error = streams.take(false, COMMIT, flag::IS_RESPONSE | flag::IS_ERROR, 1)?;
            if error != b"unavailable" {
                return Err("foreign commit disclosed more than unavailable".into());
            }
            writeln!(
                report,
                "A foreign_canary app_to_worker={} worker_to_app={} async=0",
                HEADER_LEN + body.len(),
                HEADER_LEN + error.len()
            )?;
        }
        let before = streams.input_index;
        if role == "A" && version == 1 {
            let camera: SceneNodeSetPayload =
                fresco_3d::decode_set(&streams.take(true, SET, 0, 1)?)?;
            if camera.node_id != 6 || camera.op_id != CAMERA {
                return Err("camera edit contained another node".into());
            }
            let pose = super::fixture::moved_camera();
            let received: fresco_3d::PhysicalCameraParams =
                fresco_3d::decode_exact(&camera.params)?;
            if (
                received.origin,
                received.lower_left,
                received.horizontal,
                received.vertical,
            ) != (pose.origin, pose.lower_left, pose.horizontal, pose.vertical)
            {
                return Err("camera update did not contain the prescribed moved pose".into());
            }
        }
        let mut before = before;
        if version == 2 {
            let extra_ids: &[u32] = if role == "A" { &[7, 8] } else { &[7] };
            for &id in extra_ids {
                let node = fresco_3d::decode_set(&streams.take(true, SET, 0, version)?)?;
                let surface: fresco_3d::PhysicalSurfaceParams =
                    fresco_3d::decode_exact(&node.params)?;
                if node.node_id != id
                    || node.op_id != SURFACE
                    || surface.mesh != 1
                    || surface.reflectance != super::fixture::fixture().surfaces[0].reflectance
                {
                    return Err("unexpected allocation probe".into());
                }
            }
            if role == "A" {
                let changes = streams.input_index - before;
                let denied = streams.take(true, COMMIT, flag::RESPONSE_EXPECTED, 2)?;
                if denied != [&own[..], &2_u64.to_le_bytes()].concat() {
                    return Err("wrong grant for capacity probe".into());
                }
                let reply = streams.take(false, COMMIT, flag::IS_RESPONSE | flag::IS_ERROR, 2)?;
                if reply != b"capacity" {
                    return Err("expected capacity denial".into());
                }
                writeln!(report,"A over_grant staged_bytes={changes} commit_bytes={} denial_bytes={} unchanged_version=2",HEADER_LEN+denied.len(),HEADER_LEN+reply.len())?;
                before = streams.input_index;
            }
        }
        let request = if version == 0 {
            nodes_bytes
        } else {
            streams.input_index - before
        };
        let (commit, reply) = streams.commit(&own, version)?;
        let next = version + 1;
        writeln!(report,"{role} version={next} app_to_worker_node={request} app_to_worker_commit={commit} worker_to_app_ack={reply} worker_to_app_async=0 both_directions={}",request+commit+reply)?;
    }
    streams.finish(dir, role)?;
    Ok(Trace { own, foreign })
}
