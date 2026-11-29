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
    if owner(a, out, "A", report)? == owner(b, out, "B", report)? {
        return Err("workers used the same handle".into());
    }
    Ok(())
}
