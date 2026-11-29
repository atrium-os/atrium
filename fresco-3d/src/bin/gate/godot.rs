use super::{fixture, frame, wire::Streams, Result};
use aqueduct::flag;
use fresco_3d::{PhysicalInstanceParams, CAMERA, ENVIRONMENT, INSTANCE, QUIT};
use fresco_protocol::{
    control::{OP_SCENE_NODE_CLEAR as CLEAR, OP_SCENE_NODE_SET as SET},
    scene_ops::ATRIUM_CORE_MESH as MESH,
};
use std::{fmt::Write, path::Path};

fn owner(dir: &Path, out: &Path, role: &str, report: &mut String) -> Result<[u8; 24]> {
    let (mut stream, handle) = Streams::hello(dir)?;
    let mut scene = fixture::fixture();
    let a = role == "A";
    if !a {
        scene.surfaces[1].reflectance = fixture::GREEN_PANEL;
    }
    let mut previous = Vec::new();
    for v in 0_u32..6 {
        let version = u64::from(v);
        let sets: &[(u32, u32)] = match (a, v) {
            (_, 0) => &[
                (5, ENVIRONMENT),
                (6, CAMERA),
                (1, MESH),
                (3, INSTANCE),
                (4, INSTANCE),
            ],
            (true, 1) => &[(6, CAMERA)],
            (true, 2 | 3) => &[(4, INSTANCE)],
            _ => &[],
        };
        if a && v == 1 {
            let op = fresco_protocol::control::OP_SCENE_FRAME_END;
            let stale = stream.take(true, op, flag::RESPONSE_EXPECTED, version)?;
            let denied = stream.take(false, op, flag::IS_RESPONSE | flag::IS_ERROR, version)?;
            if stale != [&handle[..], &0_u64.to_le_bytes()].concat() || denied != b"invalid" {
                return Err("wrong stale version stimulus".into());
            }
            for (extra, reason) in [(MESH, b"capacity".as_slice()), (0x7fff, b"unsupported")] {
                for (id, kind) in [(6, CAMERA), (7, extra)] {
                    let node = fresco_3d::decode_set(&stream.take(true, SET, 0, version)?)?;
                    if (node.node_id, node.op_id) != (id, kind) {
                        return Err("wrong rejection stimulus".into());
                    }
                }
                let commit = stream.take(true, op, flag::RESPONSE_EXPECTED, version)?;
                let denial = stream.take(false, op, flag::IS_RESPONSE | flag::IS_ERROR, version)?;
                if commit != [&handle[..], &version.to_le_bytes()].concat() || denial != reason {
                    return Err("expected rejection at prior scene version".into());
                }
            }
        }
        let before = stream.input_bytes();
        for &(id, kind) in sets {
            let node = fresco_3d::decode_set(&stream.take(true, SET, 0, version)?)?;
            if (node.node_id, node.op_id) != (id, kind) {
                return Err("unexpected Godot node or geometry retransmission".into());
            }
            if kind == INSTANCE
                && fresco_3d::decode_exact::<PhysicalInstanceParams>(&node.params)?
                    .surface
                    .mesh
                    != 1
            {
                return Err("instance does not reference shared geometry".into());
            }
        }
        let clears: &[u32] = match (a, v) {
            (true, 4) => &[4],
            (true, 5) => &[1, 3],
            _ => &[],
        };
        for id in clears {
            let cleared: fresco_protocol::SceneNodeClearPayload =
                fresco_3d::decode_exact(&stream.take(true, CLEAR, 0, version)?)?;
            if cleared.node_id != *id {
                return Err("cleared unexpected fixture node".into());
            }
        }
        let edit_bytes = stream.input_bytes() - before;
        let (commit, ack) = stream.commit(&handle, version)?;
        writeln!(report, "{role} version={} edit_bytes={edit_bytes} commit_bytes={commit} ack_bytes={ack} mesh_uploads={}", v + 1, usize::from(v == 0))?;
        if a {
            match v {
                1 => scene.camera = fixture::moved_camera(),
                2 => {
                    for p in &mut scene.surfaces[1].mesh.positions {
                        p[0] += 0.75;
                    }
                }
                3 => scene.surfaces[1].reflectance = fixture::GREEN_PANEL,
                4 => scene.surfaces.truncate(1),
                5 => scene.surfaces.clear(),
                _ => (),
            }
        }
        let pixels = frame::compare(&scene, dir, out, role, v + 1, report)?.raw;
        if v > 0 && (pixels != previous) != a {
            return Err("unexpected change in completed pixels".into());
        }
        previous = pixels;
    }
    if !stream
        .take(true, QUIT, flag::RESPONSE_EXPECTED, 6)?
        .is_empty()
        || !stream.take(false, QUIT, flag::IS_RESPONSE, 6)?.is_empty()
    {
        return Err("invalid shutdown".into());
    }
    stream.finish(dir, role)?;
    Ok(handle)
}

pub(super) fn verify(a: &Path, b: &Path, out: &Path, report: &mut String) -> Result<()> {
    let owner_a = owner(a, out, "A", report)?;
    let owner_b = owner(b, out, "B", report)?;
    let restart = b.with_file_name("b-restart");
    let (mut stream, fresh) = Streams::hello(&restart)?;
    if owner_a == owner_b || fresh == owner_b || fresh[16..] == owner_b[16..] {
        return Err("workers reused handles or B's generation".into());
    }
    let op = fresco_protocol::control::OP_SCENE_FRAME_END;
    let stale = stream.take(true, op, flag::RESPONSE_EXPECTED, 0)?;
    let denied = stream.take(false, op, flag::IS_RESPONSE | flag::IS_ERROR, 0)?;
    if stale != [&owner_b[..], &0_u64.to_le_bytes()].concat() || denied != b"unavailable" {
        return Err("restart accepted or omitted stale handle".into());
    }
    let initial = super::graph(b, 1)?;
    let mut replay = std::collections::BTreeMap::new();
    for _ in 0..initial.len() {
        let node = fresco_3d::decode_set(&stream.take(true, SET, 0, 0)?)?;
        replay.insert(node.node_id, (node.op_id, node.params));
    }
    stream.commit(&fresh, 0)?;
    if replay != initial || super::graph(&restart, 1)? != initial {
        return Err("new generation did not replay the accepted graph".into());
    }
    for dir in [true, false] {
        let flags = if dir {
            flag::RESPONSE_EXPECTED
        } else {
            flag::IS_RESPONSE
        };
        if !stream.take(dir, QUIT, flags, 1)?.is_empty() {
            return Err("invalid restart shutdown".into());
        }
    }
    stream.finish(&restart, "B-restart")?;
    let mut scene = fixture::fixture();
    scene.surfaces[1].reflectance = fixture::GREEN_PANEL;
    let result = frame::compare(&scene, &restart, out, "B-restart", 1, report)?;
    if result.raw != super::wire::read_bounded(&b.join("frame-6.rgba32f-le"), result.raw.len())? {
        return Err("replay output differs".into());
    }
    Ok(())
}
