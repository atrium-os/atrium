//! A bounded, broker-authored offscreen triangle on a physical GFX queue.
use super::{pages, Backend, Error, Rdna4, Session, MAX_CODES, PAGE};
use atrium_gir::{
    Function, Input, Inst, Interp, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty, ValueId,
};
use atrium_rdna4_cmd::graphics::{self, Draw};
use atrium_rdna4_compiler::{self as compiler, vertex_fetch};
use std::{collections::HashMap, io};

const EDGE: usize = 64;
const TARGET_BYTES: u64 = (EDGE * EDGE * 4) as u64;

/// Physical graphics operations needed in addition to a context's ordinary buffers.
pub trait GraphicsBackend: Backend {
    /// Verify that the physical adapter matches this draw profile.
    fn check_graphics(&self) -> io::Result<()>;
    /// Allocate device-local storage in this session’s VM.
    fn alloc_vram(&mut self, bytes: u64) -> io::Result<Self::Buf>;
    /// Submit to the graphics family and wait for its completion.
    fn run_graphics(&mut self, ring: &Self::Buf, dwords: u32) -> io::Result<()>;
}

#[derive(Clone, Copy)]
enum Color {
    Constant([u32; 4]),
    Interpolated,
}

impl Color {
    fn layout(self) -> vertex_fetch::Layout {
        match self {
            Self::Constant(_) => vertex_fetch::Layout::Position,
            Self::Interpolated => vertex_fetch::Layout::PositionColor,
        }
    }
}

struct Pipeline<B> {
    layout: vertex_fetch::Layout,
    vs: B,
    ps: B,
    vs_vgprs: u32,
    ps_vgprs: u32,
}
struct Target<B> {
    bo: B,
    width: u32,
    height: u32,
}
pub(super) struct Resources<B> {
    pipelines: HashMap<u32, Pipeline<B>>,
    targets: HashMap<u32, Target<B>>,
    rings: Option<B>,
}
impl<B> Default for Resources<B> {
    fn default() -> Self {
        Self {
            pipelines: HashMap::new(),
            targets: HashMap::new(),
            rings: None,
        }
    }
}

fn node(f: &mut Function, ty: Ty, op: Op) -> ValueId {
    let id = f.new_value(ty);
    f.body.push(Node::Inst(Inst {
        result: Some(id),
        op,
    }));
    id
}

fn stage(stage: Stage, color: Color) -> Result<compiler::Binary, Error> {
    let vec4 = Ty::V(Scalar::F32, 4);
    let vec3 = Ty::V(Scalar::F32, 3);
    let mut f = Function {
        name: "main".to_owned(),
        stage,
        inputs: vec![],
        outputs: vec![],
        local_size: [1; 3],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let mut outputs = Vec::new();
    let varying = matches!(color, Color::Interpolated);
    let offset = node(&mut f, Ty::I32, Op::Const(0));
    if stage == Stage::Vertex {
        f.inputs.push(Input {
            location: 0,
            ty: vec3,
            interp: Interp::Smooth,
        });
        let position = node(&mut f, vec3, Op::Load(Space::Input(0), offset));
        let mut xyz: Vec<_> = (0..3)
            .map(|k| node(&mut f, Ty::F32, Op::Extract(position, k)))
            .collect();
        xyz.push(node(&mut f, Ty::F32, Op::Const(1.0f32.to_bits())));
        f.outputs.push(Output {
            kind: OutputKind::Position,
            ty: vec4,
        });
        outputs.push(node(&mut f, vec4, Op::Construct(xyz)));
    }
    if varying || stage == Stage::Fragment {
        let value = match color {
            Color::Constant(rgba) => {
                let parts = rgba
                    .into_iter()
                    .map(|bits| node(&mut f, Ty::F32, Op::Const(bits)))
                    .collect();
                node(&mut f, vec4, Op::Construct(parts))
            }
            Color::Interpolated => {
                let index = if stage == Stage::Vertex { 1 } else { 0 };
                f.inputs.push(Input {
                    location: index,
                    ty: vec4,
                    interp: Interp::Smooth,
                });
                node(&mut f, vec4, Op::Load(Space::Input(index), offset))
            }
        };
        f.outputs.push(Output {
            kind: OutputKind::Location(0),
            ty: vec4,
        });
        outputs.push(value);
    }
    for op in [Op::Export(outputs), Op::Return] {
        f.body.push(Node::Inst(Inst { result: None, op }));
    }
    let bin = if stage == Stage::Vertex {
        vertex_fetch::compile(&f, color.layout().attributes())
    } else {
        compiler::compile(&f)
    }
    .map_err(|e| {
        Error::Device(io::Error::other(format!(
            "graphics stage compilation: {e:?}"
        )))
    })?;
    let abi_ok = if stage == Stage::Vertex {
        let (pointer, base, users, params): (_, _, _, &[u32]) = if varying {
            (14, 12, 8, &[0])
        } else {
            (10, 8, 4, &[])
        };
        bin.abi.vertex_buffer_sgpr() == Some(pointer)
            && bin.abi.base_vertex_sgpr() == base
            && bin.abi.user_sgprs() == users
            && bin.vs_params == params
            && bin.exports == [(12, 15)]
    } else {
        let inputs: &[(u32, Interp)] = if varying { &[(0, Interp::Smooth)] } else { &[] };
        bin.abi.user_sgprs() == 0
            && bin.ps_input_ena == compiler::ps_input::PERSP_CENTER
            && bin.ps_inputs == inputs
            && bin.exports == [(0, 15)]
    };
    if !abi_ok
        || bin.scratch_dwords != 0
        || bin.lds_bytes != 0
        || bin.code.is_empty()
        || bin.code.len() > PAGE as usize / 4
    {
        return Err(Error::Device(io::Error::other(
            "unsupported graphics stage ABI",
        )));
    }
    Ok(bin)
}

fn valid_rgba(bits: [u32; 4]) -> bool {
    bits.iter()
        .all(|&v| (0.0..=1.0).contains(&f32::from_bits(v)))
}

/// Typed graphics resources are independent of the F6 compute code handles.
impl<B: GraphicsBackend> Session<Rdna4, B> {
    /// Load two broker-compiled, GPU-read-only stages. Clients send their
    /// constant FS output, never graphics machine code or a program address.
    pub fn create_graphics_pipeline(&mut self, id: u32, rgba: [u32; 4]) -> Result<(), Error> {
        if !valid_rgba(rgba) {
            return Err(Error::Range);
        }
        self.load_graphics_pipeline(id, Color::Constant(rgba))
    }

    /// Load the broker's position and smooth per-vertex RGBA stages.
    pub fn create_graphics_varying_pipeline(&mut self, id: u32) -> Result<(), Error> {
        self.load_graphics_pipeline(id, Color::Interpolated)
    }

    fn load_graphics_pipeline(&mut self, id: u32, color: Color) -> Result<(), Error> {
        if id >= MAX_CODES || self.graphics.pipelines.contains_key(&id) {
            return Err(Error::Id(id));
        }
        self.be.check_graphics().map_err(Error::Device)?;
        self.charge(2 * PAGE)?;
        let vs = stage(Stage::Vertex, color)?;
        let ps = stage(Stage::Fragment, color)?;
        let mut upload = |bin: &compiler::Binary| -> Result<B::Buf, Error> {
            let bo = self.be.alloc(PAGE, true).map_err(Error::Device)?;
            let bytes: Vec<u8> = bin.code.iter().flat_map(|w| w.to_le_bytes()).collect();
            self.be.write(&bo, 0, &bytes).map_err(Error::Device)?;
            Ok(bo)
        };
        let pipeline = Pipeline {
            layout: color.layout(),
            vs: upload(&vs)?,
            ps: upload(&ps)?,
            vs_vgprs: vs.vgprs,
            ps_vgprs: ps.vgprs,
        };
        self.graphics.pipelines.insert(id, pipeline);
        self.bytes += 2 * PAGE;
        Ok(())
    }
    /// Release the code slots after prior synchronous work completed.
    pub fn free_graphics_pipeline(&mut self, id: u32) -> Result<(), Error> {
        self.graphics.pipelines.remove(&id).ok_or(Error::Id(id))?;
        self.bytes -= 2 * PAGE;
        Ok(())
    }

    /// A dedicated linear 64x64 RGBA8 allocation backs a smaller logical target.
    pub fn create_graphics_target(
        &mut self,
        id: u32,
        width: u32,
        height: u32,
    ) -> Result<(), Error> {
        if id >= MAX_CODES || self.graphics.targets.contains_key(&id) {
            return Err(Error::Id(id));
        }
        if !(1..=64).contains(&width) || !(1..=64).contains(&height) {
            return Err(Error::Range);
        }
        self.be.check_graphics().map_err(Error::Device)?;
        self.charge(TARGET_BYTES)?;
        let bo = self.be.alloc(TARGET_BYTES, false).map_err(Error::Device)?;
        self.graphics
            .targets
            .insert(id, Target { bo, width, height });
        self.bytes += TARGET_BYTES;
        Ok(())
    }
    /// Release the render target after prior synchronous work completed.
    pub fn free_graphics_target(&mut self, id: u32) -> Result<(), Error> {
        self.graphics.targets.remove(&id).ok_or(Error::Id(id))?;
        self.bytes -= TARGET_BYTES;
        Ok(())
    }

    /// Draw one triangle then copy the full logical rectangle to the destination BO.
    pub fn render(
        &mut self,
        pipeline: u32,
        target: u32,
        vertex: (u32, u64),
        vertices: (u32, u32),
        readback: (u32, u64),
        clear: [u32; 4],
    ) -> Result<(), Error> {
        if self.lost {
            return Err(Error::Lost(io::Error::other("context lost")));
        }
        if vertices.1 != 3 || !valid_rgba(clear) || readback.1 % 4 != 0 {
            return Err(Error::Range);
        }
        let p = self
            .graphics
            .pipelines
            .get(&pipeline)
            .ok_or(Error::Id(pipeline))?;
        let v = self.bufs.get(&vertex.0).ok_or(Error::Id(vertex.0))?;
        p.layout
            .draw_range(v.bytes, vertex.1, vertices.0, vertices.1)
            .map_err(|_| Error::Range)?;
        let dest = self.bufs.get(&readback.0).ok_or(Error::Id(readback.0))?;
        let t = self
            .graphics
            .targets
            .get(&target)
            .ok_or(Error::Id(target))?;
        let size = u64::from(t.width) * u64::from(t.height) * 4;
        if readback
            .1
            .checked_add(size)
            .is_none_or(|end| end > dest.bytes)
        {
            return Err(Error::Range);
        }
        let vertex_va = self
            .be
            .va(&v.buf)
            .checked_add(vertex.1)
            .ok_or(Error::Range)?;
        if self.graphics.rings.is_none() {
            let bytes = pages(graphics::RING_BYTES + graphics::RING_ALIGN - 1);
            self.charge(bytes)?;
            let bo = self.be.alloc_vram(bytes).map_err(Error::Device)?;
            self.graphics.rings = Some(bo);
            self.bytes += bytes;
        }
        let ring_bo = self.graphics.rings.as_ref().ok_or(Error::Range)?;
        let rings_va = self
            .be
            .va(ring_bo)
            .checked_next_multiple_of(graphics::RING_ALIGN)
            .ok_or(Error::Range)?;
        let draw = Draw {
            interpolated: p.layout == vertex_fetch::Layout::PositionColor,
            vs_va: self.be.va(&p.vs),
            ps_va: self.be.va(&p.ps),
            vs_vgprs: p.vs_vgprs,
            ps_vgprs: p.ps_vgprs,
            rings_va,
            target_va: self.be.va(&t.bo),
            vertex_va,
            first_vertex: vertices.0,
            vertex_count: vertices.1,
            width: t.width,
            height: t.height,
        };
        let ib = graphics::draw(&draw).map_err(|_| Error::Range)?;
        if ib.len() > super::RING_BYTES as usize / 4 {
            return Err(Error::Limit("graphics command ring"));
        }
        let rgba = clear.map(|v| (f32::from_bits(v) * 255.0).round_ties_even() as u8);
        self.be
            .write(&t.bo, 0, &rgba.repeat(EDGE * EDGE))
            .map_err(Error::Device)?;
        let packet: Vec<u8> = ib.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.be
            .write(&self.ring, 0, &packet)
            .map_err(Error::Device)?;
        self.be
            .run_graphics(
                &self.ring,
                u32::try_from(ib.len()).map_err(|_| Error::Range)?,
            )
            .map_err(|e| {
                self.lost = true;
                Error::Lost(e)
            })?;
        let mut surface = vec![0; TARGET_BYTES as usize];
        self.be
            .read(&t.bo, 0, &mut surface)
            .map_err(Error::Device)?;
        let mut packed = Vec::with_capacity(size as usize);
        for row in surface.chunks_exact(EDGE * 4).take(t.height as usize) {
            packed.extend_from_slice(&row[..t.width as usize * 4]);
        }
        self.be
            .write(&dest.buf, readback.1, &packed)
            .map_err(Error::Device)
    }
}
