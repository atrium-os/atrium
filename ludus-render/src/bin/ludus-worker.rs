//! The long-lived Ludus scene worker for a development host. Its standard
//! input is the owner's private channel, a connected Unix stream socket.
//!
//!   ludus-worker --token HEX32 --generation N --scene-limit BYTES
//!       --shaders DIR [--assets DIR] [--extent WxH] [--shadow-side N]
//!       [--dump-last FILE]
//!
//! `--shaders` is the directory `shaders/build.sh` wrote its `.spv` files
//! to. `--dump-last` writes the last presented frame when the owner quits:
//! width and height as `u32`s, then four little-endian `f32`s a pixel.

#![deny(clippy::undocumented_unsafe_blocks)]
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::{Renderer, Shaders};

fn err(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn spirv(dir: &Path, name: &str) -> io::Result<Vec<u32>> {
    let bytes = std::fs::read(dir.join(name))?;
    if bytes.len() % 4 != 0 || bytes.len() > 1 << 20 {
        return Err(err("shader is not SPIR-V"));
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = HashMap::new();
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        let known = matches!(
            pair[0].as_str(),
            "--token"
                | "--generation"
                | "--scene-limit"
                | "--shaders"
                | "--assets"
                | "--extent"
                | "--shadow-side"
                | "--dump-last"
        );
        if !known || opts.insert(pair[0].as_str(), pair[1].as_str()).is_some() {
            return Err(err("invalid argument"));
        }
    }
    if !pairs.remainder().is_empty() {
        return Err(err("missing argument value"));
    }
    let need = |key: &str| opts.get(key).copied().ok_or(err("missing argument"));

    let token = need("--token")?;
    if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(err("bad token"));
    }
    let token = u128::from_str_radix(token, 16).map_err(|_| err("bad token"))?.to_be_bytes();
    let generation: u64 = need("--generation")?.parse().map_err(|_| err("bad generation"))?;
    let grant: usize = need("--scene-limit")?.parse().map_err(|_| err("bad scene limit"))?;
    let (width, height) = match opts.get("--extent") {
        None => (1280, 720),
        Some(extent) => {
            let (w, h) = extent.split_once('x').ok_or(err("bad extent"))?;
            (w.parse().map_err(|_| err("bad extent"))?, h.parse().map_err(|_| err("bad extent"))?)
        }
    };
    let shadow_side: u32 = match opts.get("--shadow-side") {
        None => 4096,
        Some(side) => side.parse().map_err(|_| err("bad shadow side"))?,
    };
    let assets = match opts.get("--assets") {
        None => None,
        Some(dir) => {
            let dir = File::open(dir)?;
            if !dir.metadata()?.is_dir() {
                return Err(err("assets is not a directory"));
            }
            Some(fresco_3d::Assets::new(dir.into()))
        }
    };

    let shaders = Path::new(need("--shaders")?);
    let (vertex, fragment, shadow) = (
        spirv(shaders, "scene.vert.spv")?,
        spirv(shaders, "scene.frag.spv")?,
        spirv(shaders, "shadow.vert.spv")?,
    );
    let device = Vulkan::new(width, height).map_err(io::Error::other)?;
    let mut renderer = Renderer::new(
        device,
        &Shaders { scene_vertex: &vertex, scene_fragment: &fragment, shadow_vertex: &shadow },
        shadow_side,
    )
    .map_err(io::Error::other)?;

    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut last: Option<Vec<[f32; 4]>> = None;
    let keep = opts.contains_key("--dump-last");
    serve(stream, Config { token, generation, grant, assets }, &mut renderer, |_, frame| {
        if keep {
            last = Some(frame.colour.clone());
        }
    })?;
    if let (Some(path), Some(colour)) = (opts.get("--dump-last"), last) {
        let mut out = io::BufWriter::new(File::create(path)?);
        out.write_all(&width.to_le_bytes())?;
        out.write_all(&height.to_le_bytes())?;
        for channel in colour.iter().flatten() {
            out.write_all(&channel.to_le_bytes())?;
        }
        out.flush()?;
    }
    Ok(())
}
