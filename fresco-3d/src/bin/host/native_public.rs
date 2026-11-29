//! Operator fixture for a Python-free guest. The image oracle uses only the
//! quad, lens and colour arithmetic. Device attribution comes from the broker.
use super::{
    attest, bootstrap, cleared, client, launch, read_evidence, wait_for_exit, Job, Result,
    CALL_TIMEOUT, RENDER_UID, WORKER,
};
use fresco_3d::{
    ColourParams, PhysicalCameraParams, PhysicalEnvironmentParams, PhysicalSurfaceParams, CAMERA,
    COLOUR, ENVIRONMENT, HEIGHT, HELLO, NEGOTIATE, QUIT, SURFACE, WIDTH,
};
use fresco_protocol::{encode, mesh::MeshParams, scene_ops::ATRIUM_CORE_MESH};
use opifex::{content::hex, renderer::Pinned};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::{
        fs::{DirBuilderExt, FileExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::Path,
};

const SHA: &str = "20f115ece22c0e5c485b6e028e1ba74990d301719671067184f4b51411c33fa9";
const NAMESPACE: &str = "org.atrium.fresco.colour";
const NATIVE_DEVICE: &str = "atrium-vk-icd (amd:4609)";
const A: [f32; 3] = [0.75, 0.5, 0.25];
const B: [f32; 3] = [0.25, 0.75, 0.5];
const ALBEDO: [f32; 3] = [0.5, 0.25, 0.75];

fn pin(path: &Path) -> Result<Pinned> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let mut bytes = [0; 4201];
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != bytes.len() as u64 {
        return Err("expected the public 4,201-byte renderer bundle".into());
    }
    file.read_exact_at(&mut bytes, 0)?;
    let digest = aqueduct::cas::hash(&bytes);
    if hex(&digest) != SHA {
        return Err("public renderer digest mismatch".into());
    }
    Ok(Pinned {
        file,
        digest,
        namespace: NAMESPACE.into(),
    })
}

fn camera(socket: &mut UnixStream, x: f32) -> Result<()> {
    client::set(
        socket,
        4,
        CAMERA,
        encode(&PhysicalCameraParams {
            origin: [x, 0., 1.],
            lower_left: [x - 1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
        })?,
    )
}

struct Scene {
    handle: [u8; 24],
    binding: [u8; 32],
}

fn first_frame(
    socket: &mut UnixStream,
    token: &str,
    generation: u32,
    digest: [u8; 32],
    rgb: [f32; 3],
    gain: f32,
    stale: Option<&[u8; 24]>,
) -> Result<Scene> {
    let handle: [u8; 24] = client::rpc(socket, HELLO, &[], false)?
        .try_into()
        .map_err(|_| "bad HELLO")?;
    if hex(&handle[..16]) != token || handle[16..] != u64::from(generation).to_le_bytes() {
        return Err("handle differs from launch grant".into());
    }
    if let Some(handle) = stale {
        client::commit(socket, handle, 0, Some(b"unavailable"))?;
    }
    let mut request = [
        [0u8; 32].as_slice(),
        &COLOUR.to_le_bytes(),
        &1u32.to_le_bytes(),
    ]
    .concat();
    if client::rpc(socket, NEGOTIATE, &request, true)? != b"unavailable" {
        return Err("wrong digest denial".into());
    }
    request[..32].copy_from_slice(&digest);
    let binding = client::rpc(socket, NEGOTIATE, &request, false)?
        .try_into()
        .map_err(|_| "bad negotiated binding")?;
    client::set(
        socket,
        1,
        ATRIUM_CORE_MESH,
        encode(&MeshParams {
            positions: vec![[0., -1., 0.], [1., -1., 0.], [1., 1., 0.], [0., 1., 0.]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        })?,
    )?;
    client::set(
        socket,
        2,
        SURFACE,
        encode(&PhysicalSurfaceParams {
            mesh: 1,
            reflectance: ALBEDO,
        })?,
    )?;
    client::set(
        socket,
        3,
        ENVIRONMENT,
        encode(&PhysicalEnvironmentParams { radiance: rgb })?,
    )?;
    camera(socket, 0.)?;
    client::set(socket, 5, COLOUR, encode(&ColourParams { binding, gain })?)?;
    client::commit(socket, &handle, 0, None)?;
    Ok(Scene { handle, binding })
}

fn verify_frame(data: &[u8], rgb: [f32; 3], gain: f32, boundary: usize) -> Result<()> {
    if data.len() != WIDTH * HEIGHT * 16 {
        return Err("incomplete float plane".into());
    }
    for (i, pixel) in data.chunks_exact(16).enumerate() {
        let albedo = if i % WIDTH >= boundary {
            ALBEDO
        } else {
            [1.; 3]
        };
        let [r, g, b] = [0, 1, 2].map(|j| rgb[j] * albedo[j] * gain);
        for (val, bytes) in [b, g, r, 1.].into_iter().zip(pixel.chunks_exact(4)) {
            if bytes != val.to_le_bytes() {
                return Err(format!("pixel {i} differs from the public swizzle oracle").into());
            }
        }
    }
    Ok(())
}

fn verify(
    dir: &Path,
    rgb: [f32; 3],
    gain: f32,
    moved: bool,
    versions: usize,
    device: &str,
) -> Result<()> {
    let report = fs::read_to_string(dir.join("device.tsv"))?;
    let mut lines = report.lines();
    let header = lines.next().ok_or("missing device header")?;
    let suffix = format!(" artifact={NAMESPACE} sha256={SHA} storage_grant=200000 allocation=");
    let (reported, allocation) = header
        .split_once(&suffix)
        .ok_or("unexpected device receipt")?;
    let (bytes, family) = allocation
        .split_once(" queue_family=")
        .ok_or("missing queue family")?;
    if reported != format!("device={device}")
        || family != "0"
        || !(1..=200000).contains(&bytes.parse::<u64>()?)
    {
        return Err("unexpected device, allocation or queue family".into());
    }
    for version in 1..=versions {
        if lines.next() != Some(format!("completed={version} gain={gain}").as_str()) {
            return Err("missing GPU completion".into());
        }
        let bytes = fs::read(dir.join(format!("frame-{version}.rgba32f-le")))?;
        verify_frame(
            &bytes,
            rgb,
            gain,
            if moved && version == 2 { 60 } else { 40 },
        )?;
    }
    if lines.next().is_some() {
        return Err("unexpected extra completion".into());
    }
    let receiver = fs::read_to_string(dir.join("receiver.tsv"))?;
    let warm: Vec<_> = receiver
        .lines()
        .filter(|r| r.starts_with("in\t") && r.split('\t').nth(3) == Some("1"))
        .collect();
    let expected = if versions == 1 {
        vec![]
    } else if moved {
        vec!["in\t64\t62\t1\t0", "in\t49\t42\t1\t0"]
    } else {
        vec!["in\t49\t42\t1\t0"]
    };
    if warm != expected {
        return Err(format!("unexpected warm traffic {warm:?}").into());
    }
    Ok(())
}

fn export(job: &Job, dir: &Path, versions: usize) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    for version in 1..=versions {
        let name = format!("frame-{version}.rgba32f-le");
        fs::write(
            dir.join(&name),
            read_evidence(job, &name, (WIDTH * HEIGHT * 16) as u64, true)?,
        )?;
    }
    for (name, cap) in [
        ("requests.aq", 65536),
        ("replies.aq", 65536),
        ("receiver.tsv", 8192),
        ("device.tsv", 4096),
    ] {
        fs::write(dir.join(name), read_evidence(job, name, cap, false)?)?;
    }
    Ok(())
}

fn start(nonce: u32, role: &str, out: &Path) -> Result<(Job, UnixStream)> {
    let (socket, worker) = UnixStream::pair()?;
    socket.set_read_timeout(Some(CALL_TIMEOUT))?;
    socket.set_write_timeout(Some(CALL_TIMEOUT))?;
    let job = launch(
        WORKER,
        "fresco-3d-renderer",
        "_frescod",
        RENDER_UID,
        &format!("p{nonce:08x}{role}"),
        worker,
        out,
    )?;
    Ok((job, socket))
}

pub(super) fn run(package: &Path, out: &Path, observe: bool) -> Result<()> {
    let pins = [pin(package)?, pin(package)?, pin(package)?];
    let digest = pins[0].digest;
    fs::DirBuilder::new().mode(0o700).create(out)?;
    let mut entropy = [0; 4];
    File::open("/dev/urandom")?.read_exact(&mut entropy)?;
    let nonce = u32::from_ne_bytes(entropy);
    let mut jobs = Vec::new();
    let mut names = Vec::new();
    let result: Result<()> = (|| {
        let mut add = |role| -> Result<_> {
            let (job, wire) = start(nonce, role, out)?;
            names.push(job.name.clone());
            jobs.push(job);
            Ok(wire)
        };
        let mut a = add("a")?;
        let mut b = add("b")?;
        let first = out.join("initial");
        fs::create_dir(&first)?;
        let ids = attest(&jobs, &first)?;
        let [pin_a, pin_b, pin_c] = pins;
        let ga = bootstrap(&mut jobs[0], None, Some(pin_a), false)?;
        let gb = bootstrap(&mut jobs[1], None, Some(pin_b), false)?;
        let sa = first_frame(&mut a, &ga.0, ga.1, digest, A, 0.5, None)?;
        let sb = first_frame(&mut b, &gb.0, gb.1, digest, B, 0.75, None)?;
        if sa.binding == sb.binding || ga.0 == gb.0 {
            return Err("shared initial worker identity".into());
        }
        camera(&mut a, -0.5)?;
        client::commit(&mut a, &sa.handle, 1, None)?;
        export(&jobs[0], &out.join("a"), 2)?;
        verify(&out.join("a"), A, 0.5, true, 2, NATIVE_DEVICE)?;

        if observe {
            super::viewport::barrier(out, "a-b-live", "a-b-observed")?;
        }

        // Lose A's client after its second fence, with B's channel still live.
        drop(a);
        drop(jobs.remove(0));
        cleared(&names[..1], &first)?;
        client::commit(&mut b, &sb.handle, 1, None)?;
        if observe {
            super::viewport::barrier(out, "b-live", "b-observed")?;
        }
        let (new_job, mut c) = start(nonce, "c", out)?;
        names.push(new_job.name.clone());
        jobs.push(new_job);
        let after = out.join("replacement");
        fs::create_dir(&after)?;
        let later = attest(&jobs, &after)?;
        if later[0] != ids[1] || later[1] == ids[0] {
            return Err("unexpected replacement JID".into());
        }
        let gc = bootstrap(&mut jobs[1], None, Some(pin_c), false)?;
        let sc = first_frame(&mut c, &gc.0, gc.1, digest, A, 0.5, Some(&sa.handle))?;
        if [sa.binding, sb.binding].contains(&sc.binding) || [ga.0, gb.0].contains(&gc.0) {
            return Err("replacement reused a worker identity".into());
        }
        for (job, dir, rgb, gain, versions) in
            [(&jobs[0], "b", B, 0.75, 2), (&jobs[1], "c", A, 0.5, 1)]
        {
            export(job, &out.join(dir), versions)?;
            verify(&out.join(dir), rgb, gain, false, versions, NATIVE_DEVICE)?;
        }
        if observe {
            super::viewport::barrier(out, "b-c-live", "b-c-observed")?;
        }
        for wire in [&mut b, &mut c] {
            if !client::rpc(wire, QUIT, &[], false)?.is_empty() {
                return Err("invalid quit response".into());
            }
        }
        wait_for_exit(&mut jobs)?;
        fs::write(
            out.join("generations.tsv"),
            format!(
                "role\tjid\tgeneration\na\t{}\t{}\nb\t{}\t{}\nc\t{}\t{}\n",
                ids[0], ga.1, ids[1], gb.1, later[1], gc.1
            ),
        )?;
        Ok(())
    })();
    drop(jobs);
    let cleanup = cleared(&names, out);
    fs::write(
        out.join("cleanup.txt"),
        format!("workload={result:?}\nteardown={cleanup:?}\n"),
    )?;
    cleanup?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        os::fd::OwnedFd,
        path::PathBuf,
        process::{Command, Stdio},
    };

    #[test]
    #[ignore = "requires a Vulkan device, the extension worker and public bundle"]
    fn camera_and_sibling_on_vulkan() -> Result<()> {
        let path = PathBuf::from(
            env::var_os("FRESCO_PUBLIC_PACKAGE").ok_or("missing FRESCO_PUBLIC_PACKAGE")?,
        );
        let worker = env::var_os("FRESCO_PUBLIC_WORKER").ok_or("missing FRESCO_PUBLIC_WORKER")?;
        let out = PathBuf::from(
            env::var_os("FRESCO_PUBLIC_OUTPUT").ok_or("missing FRESCO_PUBLIC_OUTPUT")?,
        );
        let device = env::var("FRESCO_PUBLIC_DEVICE")?;
        let digest = pin(&path)?.digest;
        fs::DirBuilder::new().mode(0o700).create(&out)?;
        let start = |role: &str, gen: u32| -> Result<_> {
            let dir = out.join(role);
            fs::create_dir(&dir)?;
            let token = format!("{gen:032x}");
            let (wire, peer) = UnixStream::pair()?;
            wire.set_read_timeout(Some(CALL_TIMEOUT))?;
            wire.set_write_timeout(Some(CALL_TIMEOUT))?;
            let control = wire.try_clone()?;
            let child = Command::new(&worker)
                .arg("--output-dir")
                .arg(&dir)
                .args([
                    "--token",
                    &token,
                    "--generation",
                    &gen.to_string(),
                    "--digest",
                    SHA,
                    "--storage-limit",
                    "200000",
                    "--bundle",
                ])
                .arg(&path)
                .stdin(Stdio::from(OwnedFd::from(peer.try_clone()?)))
                .stdout(Stdio::from(OwnedFd::from(peer)))
                .stderr(File::create(dir.join("stderr"))?)
                .spawn()?;
            Ok((
                Job {
                    child,
                    control,
                    name: role.into(),
                    program: String::new(),
                    uid: 0,
                },
                wire,
                token,
            ))
        };
        let (ja, mut a, ta) = start("a", 1)?;
        let (jb, mut b, tb) = start("b", 2)?;
        let sa = first_frame(&mut a, &ta, 1, digest, A, 0.5, None)?;
        let sb = first_frame(&mut b, &tb, 2, digest, B, 0.75, None)?;
        camera(&mut a, -0.5)?;
        client::commit(&mut a, &sa.handle, 1, None)?;
        verify(&out.join("a"), A, 0.5, true, 2, &device)?;
        drop(a);
        drop(ja);
        client::commit(&mut b, &sb.handle, 1, None)?;
        let (jc, mut c, tc) = start("c", 3)?;
        let sc = first_frame(&mut c, &tc, 3, digest, A, 0.5, Some(&sa.handle))?;
        assert_ne!(sa.binding, sb.binding);
        assert!(![sa.binding, sb.binding].contains(&sc.binding));
        verify(&out.join("b"), B, 0.75, false, 2, &device)?;
        verify(&out.join("c"), A, 0.5, false, 1, &device)?;
        for wire in [&mut b, &mut c] {
            assert!(client::rpc(wire, QUIT, &[], false)?.is_empty());
        }
        wait_for_exit(&mut [jb, jc])
    }
}
