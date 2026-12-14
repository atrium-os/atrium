//! Root-side verification of two workers' captured wire streams and completed
//! output. Oracle selection uses the test role/version independently of input.

#![deny(clippy::undocumented_unsafe_blocks)]
#[path = "../../../fresco-render-core/examples/physical_scene/fixture.rs"]
mod fixture;
#[path = "../../../fresco-render-core/examples/physical_scene/reference.rs"]
mod reference;
#[path = "gate/wire.rs"]
mod wire;

#[path = "gate/frame.rs"]
mod frame;
#[path = "gate/godot.rs"]
mod godot;
use fixture::{fixture, moved_camera, GREEN_PANEL};
use std::{
    error::Error,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

fn frame(
    dir: &Path,
    out: &Path,
    role: &str,
    version: u32,
    report: &mut String,
) -> Result<frame::Compared> {
    let mut scene = fixture();
    if role == "B" {
        scene.surfaces[1].reflectance = GREEN_PANEL;
    }
    if role == "A" && version >= 2 {
        scene.camera = moved_camera();
    }
    frame::compare(&scene, dir, out, role, version, report)
}

fn graph(dir: &Path, version: u32) -> Result<std::collections::BTreeMap<u32, (u32, Vec<u8>)>> {
    let raw = wire::read_bounded(&dir.join(format!("graph-{version}.aq")), 64 * 1024)?;
    let mut input = raw.as_slice();
    let mut result = std::collections::BTreeMap::new();
    let mut buffer = [0_u8; fresco_3d::MAX_RECORD];
    while !input.is_empty() {
        let (h, p) = aqueduct::envelope::read_message(&mut input, &mut buffer)?;
        let node = fresco_3d::decode_set(p)?;
        if h.op != fresco_protocol::control::OP_SCENE_NODE_SET
            || h.opcode_class != aqueduct::CLASS_DISPLAY
            || h.flags != 0
            || result
                .insert(node.node_id, (node.op_id, node.params))
                .is_some()
        {
            return Err("invalid retained graph recording".into());
        }
    }
    Ok(result)
}

fn run(a: &Path, b: &Path, out: &Path, report: &mut String) -> Result<()> {
    let trace_a = wire::verify(a, "A", report)?;
    let trace_b = wire::verify(b, "B", report)?;
    if trace_a.own == trace_b.own || trace_a.foreign != Some(trace_b.own) {
        return Err("canary did not exercise B's actual foreign handle".into());
    }
    let a1 = frame(a, out, "A", 1, report)?;
    let a2 = frame(a, out, "A", 2, report)?;
    let b1 = frame(b, out, "B", 1, report)?;
    let b2 = frame(b, out, "B", 2, report)?;
    if b1.raw != b2.raw {
        return Err("B changed between commits".into());
    }
    let a3 = frame(a, out, "A", 3, report)?;
    let b3 = frame(b, out, "B", 3, report)?;
    if a2.raw != a3.raw || b2.raw != b3.raw {
        return Err("recovery or duplicate floor binding changed radiance".into());
    }
    let snapshot = |dir: &Path, v: u32| {
        wire::read_bounded(
            &dir.join(format!("scene-{v}.postcard")),
            fresco_3d::MAX_SNAPSHOT_BYTES,
        )
    };
    if snapshot(b, 1)? != snapshot(b, 2)? || snapshot(a, 2)? != snapshot(a, 3)? {
        return Err("retained snapshot changed during no-op or rollback".into());
    }
    for (dir, before, after) in [(a, 2, 3), (b, 1, 2)] {
        let raw_graph = |v| wire::read_bounded(&dir.join(format!("graph-{v}.aq")), 64 * 1024);
        if raw_graph(before)? != raw_graph(after)? {
            return Err("canonical retained graphs differ byte-for-byte".into());
        }
    }
    let mut g_a1 = graph(a, 1)?;
    let mut g_a2 = graph(a, 2)?;
    if g_a2 != graph(a, 3)? {
        return Err("denied A allocation survived rollback".into());
    }
    if g_a1.remove(&6) == g_a2.remove(&6) || g_a1 != g_a2 {
        return Err("successful A edit changed more than its camera".into());
    }
    let g_b2 = graph(b, 2)?;
    if graph(b, 1)? != g_b2 {
        return Err("B's retained graph changed across A's edit".into());
    }
    let mut g_b3 = graph(b, 3)?;
    let extra = g_b3
        .remove(&7)
        .ok_or("B did not retain its newly allocated node")?;
    let (kind, params) = g_b2.get(&3).ok_or("missing baseline floor binding")?;
    if extra != (*kind, params.clone()) || g_b3 != g_b2 {
        return Err("B's allocation touched unrelated retained nodes".into());
    }
    let final_snapshot = fresco_3d::decode_snapshot(&snapshot(b, 3)?)?;
    if final_snapshot.surfaces.len() != 3 {
        return Err("B's third published snapshot omitted its added floor binding".into());
    }
    writeln!(report,"A capacity denial preserved scene, graph, and 76800 frame bytes; B allocated one additional floor binding after A's denial")?;
    let mut shared_background = 0;
    let mut movement = 0;
    let mut different_material = 0;
    for i in 0..a1.rgb.len() {
        let differs = |x: [f32; 3], y: [f32; 3]| (0..3).any(|c| (x[c] - y[c]).abs() > 0.05);
        if a1.primary[i].is_none() && a2.primary[i].is_none() {
            if a1.rgb[i] != a2.rgb[i] {
                return Err("A background changed".into());
            }
            shared_background += 1;
        }
        if a1.primary[i] != a2.primary[i] && differs(a1.rgb[i], a2.rgb[i]) {
            movement += 1;
        }
        if a1.primary[i] == Some(1) && differs(a1.rgb[i], b1.rgb[i]) {
            different_material += 1;
        }
    }
    writeln!(report,"stable_background={shared_background} changed_silhouette={movement} distinct_panel_pixels={different_material} unchanged_B_bytes={}",b1.raw.len())?;
    if shared_background < 10 || movement < 10 || different_material < 10 {
        return Err("insufficient scene separation or movement".into());
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(Into::into).collect();
    let (a, b, out, godot) = match args.as_slice() {
        [a, b, out] => (a, b, out, false),
        [mode, a, b, out] if mode == Path::new("--godot") => (a, b, out, true),
        _ => {
            return Err(
                "usage: fresco-3d-gate-verify [--godot] WORKER_A WORKER_B EVIDENCE_DIR".into(),
            )
        }
    };
    fs::create_dir_all(out)?;
    let mut report = String::new();
    let result = if godot {
        godot::verify(a, b, out, &mut report)
    } else {
        run(a, b, out, &mut report)
    };
    match &result {
        Ok(()) => writeln!(report, "PHYSICAL_3D_GATE_OK")?,
        Err(e) => writeln!(report, "FAIL {e}")?,
    }
    fs::write(out.join("verification.txt"), &report)?;
    print!("{report}");
    result
}
