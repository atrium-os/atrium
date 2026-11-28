//! Signed stimulus only. The jail has a private worker channel on fd 0 and a
//! gate supervisor channel on fd 1. Neither channel provides image readback.
#[path = "../../../fresco-render-core/examples/physical_scene/fixture.rs"]
mod fixture;
#[path = "gate/window.rs"]
mod window;

use aqueduct::{envelope, flag, Header, CLASS_DISPLAY};
use fixture::Camera;
use fixture::{fixture, moved_camera, GREEN_PANEL};
use fresco_3d::{
    PhysicalCameraParams, PhysicalEnvironmentParams, PhysicalSurfaceParams, CAMERA, ENVIRONMENT,
    HELLO, SURFACE,
};
use fresco_protocol::{control, encode, scene_ops::ATRIUM_CORE_MESH, SceneNodeSetPayload};
use std::{
    error::Error,
    io::{BufRead, BufReader, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const CAMERA_ID: u32 = 6;
const TIMEOUT: Duration = Duration::from_secs(120);

fn envelope_tx(socket: &mut UnixStream, op: u16, flags: u16, payload: &[u8]) -> Result<()> {
    envelope::write_message(
        socket,
        Header::new(CLASS_DISPLAY, op, flags, payload.len().try_into()?),
        payload,
    )?;
    Ok(())
}

fn rpc(socket: &mut UnixStream, op: u16, body: &[u8], expect_error: bool) -> Result<Vec<u8>> {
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

fn set(socket: &mut UnixStream, node_id: u32, op_id: u32, params: Vec<u8>) -> Result<()> {
    let body = encode(&SceneNodeSetPayload {
        node_id,
        op_id,
        params,
    })?;
    envelope_tx(socket, control::OP_SCENE_NODE_SET, 0, &body)
}

fn set_camera(socket: &mut UnixStream, c: &Camera) -> Result<()> {
    set(
        socket,
        CAMERA_ID,
        CAMERA,
        encode(&PhysicalCameraParams {
            origin: c.origin,
            lower_left: c.lower_left,
            horizontal: c.horizontal,
            vertical: c.vertical,
        })?,
    )
}

fn commit(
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

fn command(control: &mut BufReader<UnixStream>) -> Result<String> {
    let mut line = String::new();
    control.by_ref().take(128).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err("supervisor command missing or oversized".into());
    }
    Ok(line)
}

/// Check paths from inside the application namespace at the post-ACK barrier.
fn private_namespace(root: &Path, role: &str, visible: bool) -> Result<()> {
    let entry = if visible { "window" } else { "app" };
    let bundle_name = if visible { "window" } else { "path" };
    let other = if role == "a" { "b" } else { "a" };
    let mut first = [0u8; 1];
    std::fs::File::open(root.join("atrium.toml"))?.read_exact(&mut first)?;
    std::fs::File::open(root.join(format!("bin/{entry}-{role}")))?.read_exact(&mut first)?;
    let mut own = Vec::new();
    std::fs::File::open(root.join(format!("state-{role}")))?
        .take(3)
        .read_to_end(&mut own)?;
    if own != [role.as_bytes()[0], b'\n'] {
        return Err("own state sentinel differs".into());
    }
    let mut forbidden_paths = vec![
        format!("state-{other}"),
        format!("bin/{entry}-{other}"),
        format!("var/lib/atrium/apps/org.atrium.fresco.{bundle_name}-{other}"),
        "tmp/fresco3d-evidence/frame-1.rgba32f-le".to_string(),
        "tmp/fresco3d-evidence/scene-1.postcard".to_string(),
        "tmp/fresco3d-evidence".to_string(),
        "var/lib/atrium/jails".to_string(),
        "bin/fresco-3d-renderer".to_string(),
    ];
    if visible {
        forbidden_paths.extend(
            [
                "dev/fresco0",
                "atrium/sockets/fresco-wm/fresco-wm.sock",
                "atrium/sockets/fresco-gpu",
                "atrium/sockets/aqueduct-gpu",
            ]
            .map(str::to_owned),
        );
    }
    for forbidden in forbidden_paths {
        match std::fs::symlink_metadata(root.join(&forbidden)) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                ()
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {
                return Err(format!("unexpected visible path in app jail: /{forbidden}").into())
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let name = std::env::args().next().ok_or("missing executable name")?;
    let entry = Path::new(&name).file_name().and_then(|s| s.to_str());
    let visible = matches!(entry, Some("window-a" | "window-b"));
    let signed = visible || matches!(entry, Some("app-a" | "app-b"));
    let role = match entry {
        Some("app-a" | "window-a") => "a".to_string(),
        Some("app-b" | "window-b") => "b".to_string(),
        _ => {
            let mut args = std::env::args().skip(1);
            if args.next().as_deref() != Some("--role") {
                return Err("expected app-a, app-b or --role a|b".into());
            }
            let role = args.next().ok_or("missing role")?;
            if !matches!(role.as_str(), "a" | "b") || args.next().is_some() {
                return Err("invalid role arguments".into());
            }
            role
        }
    };
    let mut worker = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let control = UnixStream::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    for stream in [&worker, &control] {
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
    }
    if visible {
        control.set_read_timeout(Some(Duration::from_secs(600)))?;
    }
    let mut parent = if visible {
        Some(window::Parent::open(&role)?)
    } else {
        None
    };
    let mut supervisor = BufReader::new(control);
    let handle: [u8; 24] = rpc(&mut worker, HELLO, &[], false)?
        .try_into()
        .map_err(|_| "HELLO returned an invalid handle")?;
    let mut scene = fixture();
    if role == "b" {
        scene.surfaces[1].reflectance = GREEN_PANEL;
    }
    for (i, surf) in scene.surfaces.iter().enumerate() {
        let mesh = u32::try_from(i)? + 1;
        set(&mut worker, mesh, ATRIUM_CORE_MESH, encode(&surf.mesh)?)?;
        set(
            &mut worker,
            mesh + 2,
            SURFACE,
            encode(&PhysicalSurfaceParams {
                mesh,
                reflectance: surf.reflectance,
            })?,
        )?;
    }
    set(
        &mut worker,
        5,
        ENVIRONMENT,
        encode(&PhysicalEnvironmentParams {
            radiance: scene.radiance,
        })?,
    )?;
    set_camera(&mut worker, &scene.camera)?;
    commit(&mut worker, &handle, 0, None)?;
    let token: String = handle[..16].iter().map(|x| format!("{x:02x}")).collect();
    let generation = u64::from_le_bytes(handle[16..].try_into()?);
    if let Some(parent) = &parent {
        let embed: String = parent.token.iter().map(|b| format!("{b:02x}")).collect();
        writeln!(supervisor.get_mut(), "READY {token} {generation} {embed}")?;
    } else {
        writeln!(supervisor.get_mut(), "READY {token} {generation}")?;
    }
    let step = command(&mut supervisor)?;
    let foreign = if role == "a" {
        let fields: Vec<_> = step.split_whitespace().collect();
        let ["STEP", token, generation] = fields.as_slice() else {
            return Err("expected STEP with foreign grant".into());
        };
        if token.len() != 32 || !token.is_ascii() {
            return Err("invalid foreign token".into());
        }
        let mut foreign = [0_u8; 24];
        for (byte, digits) in foreign.iter_mut().zip(token.as_bytes().chunks_exact(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(digits)?, 16)?;
        }
        foreign[16..].copy_from_slice(&generation.parse::<u64>()?.to_le_bytes());
        if foreign == handle {
            return Err("supervisor supplied own handle as foreign canary".into());
        }
        Some(foreign)
    } else {
        if step != "STEP\n" {
            return Err("expected STEP".into());
        }
        None
    };
    if signed {
        // The supervisor releases STEP only after both initial frames exist.
        private_namespace(Path::new("/"), &role, visible)?;
        eprintln!("APP_PRIVATE_NAMESPACE_OK {role}");
    }
    if let Some(foreign) = foreign {
        commit(&mut worker, &foreign, 1, Some(b"unavailable"))?;
        if let Some(p) = parent.as_mut() {
            p.camera_press()?;
        }
        set_camera(&mut worker, &moved_camera())?;
    }
    commit(&mut worker, &handle, 1, None)?;
    if role == "a" {
        if let Some(p) = parent.as_mut() {
            p.moved()?;
            supervisor.get_mut().write_all(b"CAMERA_MOVED\n")?;
            if command(&mut supervisor)? != "RESUME\n" {
                return Err("expected RESUME after visible A v2 capture".into());
            }
        }
    }
    // These extra floor bindings exercise the worker's per-version grant.
    // The denied transaction and the unchanged retry have separate ACKs.
    let extra = encode(&PhysicalSurfaceParams {
        mesh: 1,
        reflectance: scene.surfaces[0].reflectance,
    })?;
    set(&mut worker, 7, SURFACE, extra.clone())?;
    if role == "a" {
        set(&mut worker, 8, SURFACE, extra)?;
        commit(&mut worker, &handle, 2, Some(b"capacity"))?;
    }
    commit(&mut worker, &handle, 2, None)?;
    supervisor.get_mut().write_all(b"DONE\n")?;
    if command(&mut supervisor)? != "QUIT\n" {
        return Err("expected QUIT".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::private_namespace;
    use std::{fs, io, os::unix::fs::DirBuilderExt, path::PathBuf};
    #[test]
    fn each_role_verifies_its_private_paths_and_rejects_leaked_state() -> io::Result<()> {
        let root: PathBuf =
            std::env::temp_dir().join(format!("fresco-3d-namespace-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = (|| -> io::Result<()> {
            for (role, other, visible) in [
                ("a", "b", false),
                ("b", "a", false),
                ("a", "b", true),
                ("b", "a", true),
            ] {
                let entry = if visible { "window" } else { "app" };
                let jail = root.join(format!("{entry}-{role}"));
                fs::create_dir_all(jail.join("bin"))?;
                fs::write(jail.join("atrium.toml"), b"[app]")?;
                fs::write(jail.join(format!("bin/{entry}-{role}")), b"entry")?;
                fs::write(jail.join(format!("state-{role}")), format!("{role}\n"))?;
                assert!(private_namespace(&jail, role, visible).is_ok());
                let leaked = jail.join(format!("state-{other}"));
                fs::write(&leaked, b"secret")?;
                assert!(private_namespace(&jail, role, visible).is_err());
                fs::remove_file(leaked)?;
                if visible {
                    for forbidden in [
                        "dev/fresco0",
                        "atrium/sockets/fresco-wm/fresco-wm.sock",
                        "atrium/sockets/fresco-gpu",
                        "atrium/sockets/aqueduct-gpu",
                    ] {
                        let path = jail.join(forbidden);
                        fs::create_dir_all(path.parent().unwrap())?;
                        fs::write(&path, b"unexpected")?;
                        assert!(private_namespace(&jail, role, true).is_err());
                        fs::remove_file(path)?;
                    }
                }
                fs::create_dir_all(jail.join("tmp/fresco3d-evidence"))?;
                fs::write(
                    jail.join("tmp/fresco3d-evidence/frame-1.rgba32f-le"),
                    b"frame",
                )?;
                assert!(private_namespace(&jail, role, visible).is_err());
                fs::remove_dir_all(jail.join("tmp"))?;
                // ENOTDIR is an unexpected filesystem error, never proof of isolation.
                fs::write(jail.join("tmp"), b"not a directory")?;
                assert!(private_namespace(&jail, role, visible).is_err());
            }
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
