//! Jailed 3D producer app for the Fenestra §19c VM gate: connects to frescod
//! over `/atrium/sockets/fresco/fresco.sock`, publishes the 81-vertex /
//! 96-triangle notched plate (`ATRIUM_CORE_MESH`) and camera view
//! (`ATRIUM_CORE_MESH_VIEW`), and updates the camera on remote arrow presses.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::error::Error;

use fresco_client::{Connection, Event};
use fresco_protocol::{
    mesh::{MeshParams, MeshViewParams},
    scene_ops, WindowHints,
};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 128;
const MESH: u32 = 1;
const CAMERA: u32 = 2;

fn geometry() -> MeshParams {
    let mut positions = Vec::new();
    let mut triangles = Vec::new();
    for j in 0..=8_u8 {
        for i in 0..=8_u8 {
            let u = f32::from(i) / 8.0;
            let z = 2.0 + 2.0 * u;
            positions.push([-1.0 + 3.0 * u, (f32::from(j) / 8.0 - 0.5) * z * 0.5, z]);
            if i < 8 && j < 8 && (i < 4 || j < 4) {
                let n = 9 * j + i;
                triangles.extend([[n, n + 1, n + 10], [n, n + 9, n + 10]]);
            }
        }
    }
    MeshParams {
        positions,
        triangles,
    }
}

fn camera(x: f32) -> MeshViewParams {
    MeshViewParams {
        mesh: MESH,
        clip_from_mesh: [
            [1., 0., 0., -x],
            [0., 1., 0., 0.],
            [0., 0., 0.5, 0.],
            [0., 0., 1., 0.],
        ],
        viewport: [0., 0., WIDTH as f32, HEIGHT as f32],
        color: [1., 0., 0., 1.],
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut conn = Connection::connect_default()?;
    let hints = WindowHints {
        min_size: Some((WIDTH, HEIGHT)),
        server_decorations: Some(false),
        initial_position: Some((100, 100)),
        ..Default::default()
    };
    let win = conn.window_create(WIDTH, HEIGHT, "Fenestra 3D Gate", hints)?;
    conn.set_default_window(u16::try_from(win)?);

    conn.scene_frame_begin()?;
    conn.scene_node_set(MESH, scene_ops::ATRIUM_CORE_MESH, &geometry())?;
    conn.scene_node_set(CAMERA, scene_ops::ATRIUM_CORE_MESH_VIEW, &camera(0.0))?;
    conn.scene_frame_end()?;
    conn.window_present(win)?;
    eprintln!("FENESTRA_3D_APP_READY win={win}");

    loop {
        match conn.wait_event(None)? {
            Some(Event::Key {
                hid_usage,
                pressed: true,
                modifiers: 0,
                ..
            }) if hid_usage == 0x4f || hid_usage == 0x50 => {
                let x = if hid_usage == 0x4f { 0.5 } else { 0.0 };
                conn.scene_frame_begin()?;
                conn.scene_node_set(CAMERA, scene_ops::ATRIUM_CORE_MESH_VIEW, &camera(x))?;
                conn.scene_frame_end()?;
                conn.window_present(win)?;
                eprintln!("FENESTRA_3D_APP_MOVED win={win} x={x}");
            }
            Some(Event::CloseRequested { .. }) | None => break,
            Some(_) => {}
        }
    }
    Ok(())
}
