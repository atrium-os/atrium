//! A game's own surface stage: the SPIR-V of a fragment stage that a
//! title ships in its bundle, and the checks it passes before a renderer
//! is given it.
//!
//! The stage is the system's scene fragment stage with the game's
//! `surface` function in it (docs/spec/ludus.md §9.20). It arrives as
//! bytes from a party we do not trust, and [`admit`] takes it only if
//! every instruction is one of a short list and the module can do nothing
//! but compute colours from the inputs the interface names:
//!
//! - its only variables outside functions are the interface's, each of the
//!   interface's type and no block larger than the buffer bound there;
//! - it stores only to its own function variables and its three outputs,
//!   and reaches into memory only by constant indices that are in range;
//! - it has no loop (every branch goes forward), no recursion, no discard
//!   and no built-in, so the instructions one pixel runs are bounded, and
//!   [`MAX_STAGE_WORK`] bounds them.
//!
//! This is admission, not isolation: the stage runs in the title's own GPU
//! context whatever it does, and a driver must still survive it.

use std::collections::{HashMap, HashSet};

/// The longest stage taken, in bytes.
pub const MAX_STAGE_BYTES: usize = 64 * 1024;
/// The most instructions one pixel may run, calls counted through.
pub const MAX_STAGE_WORK: u64 = 4096;
/// Which interface [`admit`] checks: a stage cooked for another is refused
/// by the loader before its bytes are read.
pub const STAGE_INTERFACE: u32 = 2;
/// The bytes of the block of the game's own numbers: sixteen floats.
pub const STAGE_OWN_BYTES: usize = 64;

/// The frame's block and the draw's, as the system's stages declare them.
const FRAME_BYTES: u32 = 128;
const DRAW_BYTES: u32 = 128;
const MAX_IDS: u32 = 1 << 16;
const MAX_FUNCTIONS: usize = 32;
const MAX_NESTING: u32 = 8;

#[derive(Clone, Debug, PartialEq)]
enum Type {
    Void,
    Bool,
    Int { signed: bool },
    Float,
    Vector { of: u32, count: u32 },
    Matrix { column: u32, count: u32 },
    Image,
    Sampled,
    Array { of: u32, length: u32 },
    Struct { members: Vec<u32> },
    Pointer { class: u32, to: u32 },
    Function,
}

const CLASS_UNIFORM_CONSTANT: u32 = 0;
const CLASS_INPUT: u32 = 1;
const CLASS_UNIFORM: u32 = 2;
const CLASS_OUTPUT: u32 = 3;
const CLASS_FUNCTION: u32 = 7;
const CLASS_PUSH_CONSTANT: u32 = 9;

#[derive(Default)]
struct Decorations {
    location: Option<u32>,
    binding: Option<u32>,
    set: Option<u32>,
    block: bool,
    array_stride: Option<u32>,
}

#[derive(Default)]
struct Function {
    id: u32,
    instructions: u64,
    calls: Vec<u32>,
    /// Where each block begins, by its label.
    labels: HashMap<u32, usize>,
    /// Where each branch is, and the labels it may go to.
    branches: Vec<(usize, Vec<u32>)>,
}

#[derive(Default)]
struct Module {
    bound: u32,
    defined: HashSet<u32>,
    types: HashMap<u32, Type>,
    /// Unsigned 32-bit constants by id, for array lengths and indices.
    constants: HashMap<u32, u32>,
    decorations: HashMap<u32, Decorations>,
    offsets: HashMap<(u32, u32), u32>,
    matrix_strides: HashMap<(u32, u32), u32>,
    /// The pointer type of everything that is a pointer: variables,
    /// parameters and what access chains give.
    pointers: HashMap<u32, u32>,
    globals: Vec<(u32, u32)>,
    glsl: Option<u32>,
    entry: Option<u32>,
    functions: Vec<Function>,
}

/// An admitted stage: what a renderer makes a pipeline from.
#[derive(Debug)]
pub struct Stage {
    /// The module, as a device takes it.
    pub words: Vec<u32>,
    /// The content hash it was loaded by.
    pub asset: [u8; 32],
}

impl Stage {
    /// The stage in `bytes`, loaded by `asset`, if [`admit`] takes it.
    pub fn from_bytes(bytes: &[u8], asset: [u8; 32]) -> Result<Self, &'static str> {
        Ok(Self { words: admit(bytes)?, asset })
    }

    pub(crate) fn charge(&self) -> usize {
        128usize.saturating_add(self.words.len().saturating_mul(4))
    }
}

/// The stage's words, if it is one a renderer may be given; else why not.
pub fn admit(bytes: &[u8]) -> Result<Vec<u32>, &'static str> {
    if bytes.len() > MAX_STAGE_BYTES {
        return Err("stage: too long");
    }
    if bytes.len() < 20 || bytes.len() % 4 != 0 {
        return Err("stage: not SPIR-V");
    }
    let words: Vec<u32> =
        bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
    let [magic, version, _generator, bound, schema] = [words[0], words[1], words[2], words[3], words[4]];
    if magic != 0x0723_0203 || version != 0x0001_0000 || schema != 0 {
        return Err("stage: not SPIR-V 1.0");
    }
    if bound == 0 || bound > MAX_IDS {
        return Err("stage: too many ids");
    }
    let mut module = Module { bound, ..Module::default() };
    let mut rest = &words[5..];
    let mut inside: Option<Function> = None;
    while let Some(&first) = rest.first() {
        let (count, op) = ((first >> 16) as usize, first & 0xffff);
        if count == 0 || count > rest.len() {
            return Err("stage: a broken instruction");
        }
        let (instruction, after) = rest.split_at(count);
        module.take(op, &instruction[1..], &mut inside)?;
        rest = after;
    }
    if inside.is_some() {
        return Err("stage: a function without an end");
    }
    module.interface()?;
    module.work()?;
    Ok(words)
}

impl Module {
    fn define(&mut self, id: u32) -> Result<(), &'static str> {
        if id == 0 || id >= self.bound || !self.defined.insert(id) {
            return Err("stage: an id out of range or made twice");
        }
        Ok(())
    }

    fn kind(&self, id: u32) -> Result<&Type, &'static str> {
        self.types.get(&id).ok_or("stage: a type that is not declared")
    }

    fn constant(&self, id: u32) -> Result<u32, &'static str> {
        self.constants.get(&id).copied().ok_or("stage: an index or length that is not a constant")
    }

    /// One instruction, `a` its operands.
    fn take(&mut self, op: u32, a: &[u32], inside: &mut Option<Function>) -> Result<(), &'static str> {
        let at = |i: usize| a.get(i).copied().ok_or("stage: a short instruction");
        if let Some(function) = inside.as_mut() {
            function.instructions += 1;
        }
        match op {
            // Words for people: source, names, lines.
            3 | 4 | 5 | 6 | 8 | 317 | 330 => Ok(()),
            // OpString.
            7 => self.define(at(0)?),
            // OpExtInstImport: the GLSL functions and no other set.
            11 => {
                self.define(at(0)?)?;
                if text(&a[1..]) != Some("GLSL.std.450") || self.glsl.replace(at(0)?).is_some() {
                    return Err("stage: an instruction set other than GLSL.std.450");
                }
                Ok(())
            }
            // OpMemoryModel: logical, GLSL450.
            14 => (a == [0, 1]).then_some(()).ok_or("stage: a memory model other than logical"),
            // OpEntryPoint: one, a fragment stage's.
            15 => {
                if at(0)? != 4 || self.entry.replace(at(1)?).is_some() {
                    return Err("stage: not one fragment entry point");
                }
                Ok(())
            }
            // OpExecutionMode: OriginUpperLeft and nothing else (no depth).
            16 => (at(1)? == 7).then_some(()).ok_or("stage: an execution mode other than the origin's"),
            // OpCapability: Shader.
            17 => (a == [1]).then_some(()).ok_or("stage: a capability beyond Shader"),
            19..=33 => self.declare(op, a),
            // OpConstantTrue, OpConstantFalse, OpConstantNull, OpConstantComposite.
            41 | 42 | 44 | 46 => {
                self.value(at(0)?)?;
                self.define(at(1)?)
            }
            // OpConstant: 32 bits.
            43 => {
                self.value(at(0)?)?;
                self.define(at(1)?)?;
                if a.len() != 3 {
                    return Err("stage: a constant that is not 32 bits");
                }
                if self.kind(at(0)?)? == (&Type::Int { signed: false }) || self.kind(at(0)?)? == (&Type::Int { signed: true }) {
                    self.constants.insert(at(1)?, at(2)?);
                }
                Ok(())
            }
            // OpFunction.
            54 => {
                if inside.is_some() || self.functions.len() >= MAX_FUNCTIONS {
                    return Err("stage: a function inside a function, or too many");
                }
                self.value(at(0)?)?;
                self.define(at(1)?)?;
                *inside = Some(Function { id: at(1)?, instructions: 1, ..Function::default() });
                Ok(())
            }
            // OpFunctionParameter: a value, or a pointer to the caller's own.
            55 => {
                self.define(at(1)?)?;
                if let Type::Pointer { class, .. } = *self.kind(at(0)?)? {
                    if class != CLASS_FUNCTION {
                        return Err("stage: a parameter that points outside its caller");
                    }
                    self.pointers.insert(at(1)?, at(0)?);
                }
                Ok(())
            }
            // OpFunctionEnd.
            56 => {
                let function = inside.take().ok_or("stage: an end without a function")?;
                for (from, targets) in &function.branches {
                    for target in targets {
                        // Forward only: a block that is gone to begins
                        // after the branch that goes to it.
                        if function.labels.get(target).is_none_or(|begins| begins <= from) {
                            return Err("stage: a loop");
                        }
                    }
                }
                self.functions.push(function);
                Ok(())
            }
            // OpFunctionCall.
            57 => {
                self.value(at(0)?)?;
                self.define(at(1)?)?;
                for argument in &a[3.min(a.len())..] {
                    if let Some(pointer) = self.pointers.get(argument) {
                        if !matches!(self.kind(*pointer)?, Type::Pointer { class: CLASS_FUNCTION, .. }) {
                            return Err("stage: an argument that points outside its caller");
                        }
                    }
                }
                inside.as_mut().ok_or("stage: a call outside a function")?.calls.push(at(2)?);
                Ok(())
            }
            // OpVariable.
            59 => {
                self.define(at(1)?)?;
                let Type::Pointer { class, to } = *self.kind(at(0)?)? else {
                    return Err("stage: a variable that is not a pointer");
                };
                if class != at(2)? || a.len() != 3 {
                    return Err("stage: a variable of two storage classes, or with an initial value");
                }
                if matches!(self.kind(to)?, Type::Pointer { .. }) {
                    return Err("stage: a pointer to a pointer");
                }
                match (inside.is_some(), class) {
                    (true, CLASS_FUNCTION) => {}
                    (false, CLASS_UNIFORM_CONSTANT | CLASS_INPUT | CLASS_UNIFORM | CLASS_OUTPUT | CLASS_PUSH_CONSTANT) => {
                        self.globals.push((at(1)?, at(0)?));
                    }
                    _ => return Err("stage: a variable of a storage class the interface has none of"),
                }
                self.pointers.insert(at(1)?, at(0)?);
                Ok(())
            }
            // OpLoad.
            61 => {
                self.value(at(0)?)?;
                self.define(at(1)?)?;
                self.pointers.contains_key(&at(2)?).then_some(()).ok_or("stage: a load through what is no pointer")
            }
            // OpStore: to a function's own variable or an output.
            62 => {
                let pointer = self.pointers.get(&at(0)?).ok_or("stage: a store through what is no pointer")?;
                match self.kind(*pointer)? {
                    Type::Pointer { class: CLASS_FUNCTION | CLASS_OUTPUT, .. } => Ok(()),
                    _ => Err("stage: a store to memory that is not its own"),
                }
            }
            // OpAccessChain, OpInBoundsAccessChain: constant indices, in range.
            65 | 66 => {
                self.define(at(1)?)?;
                let base = *self.pointers.get(&at(2)?).ok_or("stage: a chain from what is no pointer")?;
                let (Type::Pointer { class, to }, Type::Pointer { class: result, .. }) = (self.kind(base)?, self.kind(at(0)?)?)
                else {
                    return Err("stage: a chain that is not from a pointer to a pointer");
                };
                if class != result {
                    return Err("stage: a chain that changes its storage class");
                }
                let mut reached = *to;
                for index in &a[3..] {
                    let index = self.constant(*index)?;
                    reached = match self.kind(reached)? {
                        Type::Struct { members } => *members.get(index as usize).ok_or("stage: an index out of range")?,
                        Type::Array { of, length } if index < *length => *of,
                        Type::Vector { of, count } if index < *count => *of,
                        Type::Matrix { column, count } if index < *count => *column,
                        _ => return Err("stage: an index out of range"),
                    };
                }
                self.pointers.insert(at(1)?, at(0)?);
                Ok(())
            }
            // OpDecorate.
            71 => {
                let entry = self.decorations.entry(at(0)?).or_default();
                match (at(1)?, a.get(2).copied()) {
                    // RelaxedPrecision, Flat, NoContraction.
                    (0 | 14 | 42, None) => {}
                    (2, None) => entry.block = true,
                    (6, Some(stride)) => entry.array_stride = Some(stride),
                    (30, Some(location)) => entry.location = Some(location),
                    (33, Some(binding)) => entry.binding = Some(binding),
                    (34, Some(set)) => entry.set = Some(set),
                    _ => return Err("stage: a decoration the interface has none of"),
                }
                Ok(())
            }
            // OpMemberDecorate.
            72 => {
                let member = (at(0)?, at(1)?);
                match (at(2)?, a.get(3).copied()) {
                    // RelaxedPrecision, ColMajor.
                    (0 | 5, None) => {}
                    (7, Some(stride)) => {
                        self.matrix_strides.insert(member, stride);
                    }
                    (35, Some(offset)) => {
                        self.offsets.insert(member, offset);
                    }
                    _ => return Err("stage: a decoration the interface has none of"),
                }
                Ok(())
            }
            // OpExtInst: a GLSL function that takes and gives values.
            12 => {
                self.value(at(0)?)?;
                self.define(at(1)?)?;
                let pure = matches!(at(3)?, 1..=34 | 37..=50 | 66..=72 | 79..=81);
                (Some(at(2)?) == self.glsl && pure).then_some(()).ok_or("stage: a function the interface has none of")
            }
            // Sampling a texture: at the level it works out, or a given one.
            87 | 88 => {
                self.value(at(0)?)?;
                self.define(at(1)?)?;
                match a.get(4) {
                    None | Some(1 | 2) => Ok(()),
                    Some(_) => Err("stage: a way of sampling the interface has none of"),
                }
            }
            // Values from values: shuffles, composites, conversions,
            // arithmetic without integer division, comparisons, logic,
            // bits, derivatives, and OpPhi.
            79..=82 | 84 | 109..=112 | 124 | 126..=133 | 136 | 140..=148 | 154..=157 | 164..=191 | 194..=200
            | 207..=209 | 245 => {
                self.value(at(0)?)?;
                self.define(at(1)?)
            }
            // OpSelectionMerge.
            247 => Ok(()),
            // OpLabel.
            248 => {
                self.define(at(0)?)?;
                let function = inside.as_mut().ok_or("stage: a block outside a function")?;
                function.labels.insert(at(0)?, function.instructions as usize);
                Ok(())
            }
            // OpBranch, OpBranchConditional, OpSwitch.
            249 | 250 | 251 => {
                let targets: Vec<u32> = match op {
                    249 => vec![at(0)?],
                    250 => vec![at(1)?, at(2)?],
                    _ => std::iter::once(at(1)?).chain(a[2.min(a.len())..].chunks(2).filter_map(|c| c.get(1).copied())).collect(),
                };
                let function = inside.as_mut().ok_or("stage: a branch outside a function")?;
                function.branches.push((function.instructions as usize, targets));
                Ok(())
            }
            // OpReturn, OpReturnValue, OpUnreachable.
            253 | 254 | 255 => inside.is_some().then_some(()).ok_or("stage: a return outside a function"),
            246 => Err("stage: a loop"),
            252 => Err("stage: a discard"),
            _ => Err("stage: an instruction the interface has none of"),
        }
    }

    /// The type of a result that is a value: declared, and no pointer.
    fn value(&self, kind: u32) -> Result<(), &'static str> {
        match self.kind(kind)? {
            Type::Pointer { .. } => Err("stage: a pointer made by other than a variable or a chain"),
            _ => Ok(()),
        }
    }

    fn declare(&mut self, op: u32, a: &[u32]) -> Result<(), &'static str> {
        let at = |i: usize| a.get(i).copied().ok_or("stage: a short instruction");
        let id = at(0)?;
        self.define(id)?;
        let kind = match op {
            19 => Type::Void,
            20 => Type::Bool,
            21 if at(1)? == 32 => Type::Int { signed: at(2)? == 1 },
            22 if at(1)? == 32 => Type::Float,
            23 if (2..=4).contains(&at(2)?) => {
                if !matches!(self.kind(at(1)?)?, Type::Bool | Type::Int { .. } | Type::Float) {
                    return Err("stage: a vector of what is no number");
                }
                Type::Vector { of: at(1)?, count: at(2)? }
            }
            24 if (2..=4).contains(&at(2)?) => {
                if !matches!(self.kind(at(1)?)?, Type::Vector { .. }) {
                    return Err("stage: a matrix of what is no vector");
                }
                Type::Matrix { column: at(1)?, count: at(2)? }
            }
            // A two-dimensional texture to sample: of floats, not a depth
            // image, an array or multisampled, of no named format.
            25 if a.len() == 8 && a[2..] == [1, 0, 0, 0, 1, 0] && self.kind(at(1)?)? == &Type::Float => Type::Image,
            27 if self.kind(at(1)?)? == &Type::Image => Type::Sampled,
            28 => {
                let length = self.constant(at(2)?)?;
                if length == 0 || length > 64 || matches!(self.kind(at(1)?)?, Type::Pointer { .. } | Type::Image | Type::Sampled) {
                    return Err("stage: an array the interface has none of");
                }
                Type::Array { of: at(1)?, length }
            }
            30 if a.len() <= 33 => {
                for member in &a[1..] {
                    if matches!(self.kind(*member)?, Type::Pointer { .. } | Type::Image | Type::Sampled) {
                        return Err("stage: a structure of what is no value");
                    }
                }
                Type::Struct { members: a[1..].to_vec() }
            }
            32 => {
                self.kind(at(2)?)?;
                Type::Pointer { class: at(1)?, to: at(2)? }
            }
            33 => Type::Function,
            _ => return Err("stage: a type the interface has none of"),
        };
        self.types.insert(id, kind);
        Ok(())
    }

    /// The bytes a value of this type spans in a block.
    fn span(&self, kind: u32, matrix_stride: Option<u32>, depth: u32) -> Result<u32, &'static str> {
        if depth > MAX_NESTING {
            return Err("stage: types nested too deep");
        }
        let over = "stage: a block too large";
        match self.kind(kind)? {
            Type::Int { .. } | Type::Float => Ok(4),
            Type::Vector { of, count } => self.span(*of, None, depth + 1)?.checked_mul(*count).ok_or(over),
            Type::Matrix { count, .. } => matrix_stride.unwrap_or(16).checked_mul(*count).ok_or(over),
            Type::Array { of, length } => {
                let each = self.span(*of, matrix_stride, depth + 1)?;
                let stride = self.decorations.get(&kind).and_then(|d| d.array_stride).unwrap_or(each).max(each);
                stride.checked_mul(*length).ok_or(over)
            }
            Type::Struct { members } => {
                let mut end = 0u32;
                for (i, member) in members.iter().enumerate() {
                    let at = (kind, i as u32);
                    let offset = *self.offsets.get(&at).ok_or("stage: a block member with no offset")?;
                    let span = self.span(*member, self.matrix_strides.get(&at).copied(), depth + 1)?;
                    end = end.max(offset.checked_add(span).ok_or(over)?);
                }
                Ok(end)
            }
            _ => Err("stage: a block of what is no number"),
        }
    }

    /// Every variable outside the functions is one of the interface's, of
    /// its type, once; and the three outputs are all there.
    fn interface(&self) -> Result<(), &'static str> {
        let mut seen = HashSet::new();
        for &(id, pointer) in &self.globals {
            let Type::Pointer { class, to } = *self.kind(pointer)? else {
                return Err("stage: a variable that is not a pointer");
            };
            let none = Decorations::default();
            let d = self.decorations.get(&id).unwrap_or(&none);
            let vector = |of: Type, count: u32| -> Result<bool, &'static str> {
                Ok(matches!(self.kind(to)?, Type::Vector { of: o, count: c } if *c == count && self.kind(*o)? == &of))
            };
            let block = |most: u32| -> Result<bool, &'static str> {
                let blocked = self.decorations.get(&to).is_some_and(|d| d.block);
                Ok(blocked && matches!(self.kind(to)?, Type::Struct { .. }) && self.span(to, None, 0)? <= most)
            };
            let (slot, fits) = match (class, d.location, d.set, d.binding) {
                (CLASS_INPUT, Some(0), None, None) => ("in 0", vector(Type::Float, 3)?),
                (CLASS_INPUT, Some(1), None, None) => ("in 1", vector(Type::Float, 2)?),
                (CLASS_INPUT, Some(4), None, None) => ("in 4", vector(Type::Float, 3)?),
                (CLASS_OUTPUT, Some(0), None, None) => ("out 0", vector(Type::Float, 4)?),
                (CLASS_OUTPUT, Some(1), None, None) => ("out 1", vector(Type::Float, 4)?),
                (CLASS_OUTPUT, Some(2), None, None) => ("out 2", vector(Type::Int { signed: false }, 2)?),
                (CLASS_UNIFORM, None, Some(0), Some(0)) => ("frame", block(FRAME_BYTES)?),
                (CLASS_UNIFORM, None, Some(3), Some(0)) => ("own", block(STAGE_OWN_BYTES as u32)?),
                (CLASS_UNIFORM_CONSTANT, None, Some(0), Some(1)) => ("shadow", self.kind(to)? == &Type::Sampled),
                (CLASS_UNIFORM_CONSTANT, None, Some(1), Some(0)) => ("base", self.kind(to)? == &Type::Sampled),
                (CLASS_PUSH_CONSTANT, None, None, None) => ("draw", block(DRAW_BYTES)?),
                _ => return Err("stage: a variable the interface has none of"),
            };
            if !fits {
                return Err("stage: an interface variable of another type or size");
            }
            if !seen.insert(slot) {
                return Err("stage: an interface variable twice");
            }
        }
        if !["out 0", "out 1", "out 2"].iter().all(|out| seen.contains(out)) {
            return Err("stage: an output is missing");
        }
        Ok(())
    }

    /// The instructions one pixel runs at most, calls counted through, are
    /// within [`MAX_STAGE_WORK`]; nothing calls itself.
    fn work(&self) -> Result<(), &'static str> {
        let entry = self.entry.ok_or("stage: not one fragment entry point")?;
        let by_id: HashMap<u32, &Function> = self.functions.iter().map(|f| (f.id, f)).collect();
        fn cost(
            id: u32,
            by_id: &HashMap<u32, &Function>,
            known: &mut HashMap<u32, u64>,
            open: &mut HashSet<u32>,
        ) -> Result<u64, &'static str> {
            if let Some(&cost) = known.get(&id) {
                return Ok(cost);
            }
            let function = by_id.get(&id).ok_or("stage: a call of what is no function")?;
            if !open.insert(id) {
                return Err("stage: a function that calls itself");
            }
            let mut total = function.instructions;
            for callee in &function.calls {
                total = total.saturating_add(cost(*callee, by_id, known, open)?);
            }
            open.remove(&id);
            known.insert(id, total);
            Ok(total)
        }
        // At most MAX_FUNCTIONS deep, since nothing is entered twice.
        if cost(entry, &by_id, &mut HashMap::new(), &mut HashSet::new())? > MAX_STAGE_WORK {
            return Err("stage: too much work for a pixel");
        }
        Ok(())
    }
}

/// A literal string's text: its bytes up to the first zero.
fn text(words: &[u32]) -> Option<&'static str> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take_while(|b| *b != 0).collect();
    // The one name wanted is compared, never kept.
    (bytes == b"GLSL.std.450").then_some("GLSL.std.450")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn i(op: u32, operands: &[u32]) -> Vec<u32> {
        let mut words = vec![((operands.len() as u32 + 1) << 16) | op];
        words.extend_from_slice(operands);
        words
    }

    fn name(text: &str) -> Vec<u32> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        bytes.resize(bytes.len().div_ceil(4) * 4, 0);
        bytes.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
    }

    // The ids of the smallest stage: it stores a constant to each output.
    const VOID: u32 = 1;
    const FLOAT: u32 = 3;
    const V4: u32 = 4;
    const UINT: u32 = 6;
    const COLOUR: u32 = 9;
    const MAIN: u32 = 12;
    pub(crate) const ENTRY_BLOCK: u32 = 13;
    const ONE: u32 = 14;
    const ZERO_U: u32 = 16;
    const GLSL: u32 = 18;
    const FOUR_U: u32 = 19;
    /// Ids from here on are a test's own.
    const FREE: u32 = 30;

    /// A stage of the smallest kind with more put in: `heads` before the
    /// types, `globals` after them, `functions` before `main`, and `body`
    /// at the start of `main`.
    pub(crate) fn stage(heads: &[Vec<u32>], globals: &[Vec<u32>], functions: &[Vec<u32>], body: &[Vec<u32>]) -> Vec<u8> {
        let mut entry = vec![4, MAIN];
        entry.extend(name("main"));
        let mut import = vec![GLSL];
        import.extend(name("GLSL.std.450"));
        let mut all: Vec<Vec<u32>> = vec![
            i(17, &[1]),
            i(11, &import),
            i(14, &[0, 1]),
            i(15, &entry),
            i(16, &[MAIN, 7]),
            i(71, &[COLOUR, 30, 0]),
            i(71, &[10, 30, 1]),
            i(71, &[11, 30, 2]),
        ];
        all.extend_from_slice(heads);
        all.extend([
            i(19, &[VOID]),
            i(33, &[2, VOID]),
            i(22, &[FLOAT, 32]),
            i(23, &[V4, FLOAT, 4]),
            i(32, &[5, CLASS_OUTPUT, V4]),
            i(21, &[UINT, 32, 0]),
            i(23, &[7, UINT, 2]),
            i(32, &[8, CLASS_OUTPUT, 7]),
            i(43, &[FLOAT, ONE, 1.0f32.to_bits()]),
            i(44, &[V4, 15, ONE, ONE, ONE, ONE]),
            i(43, &[UINT, ZERO_U, 0]),
            i(43, &[UINT, FOUR_U, 4]),
            i(44, &[7, 17, ZERO_U, ZERO_U]),
            i(59, &[5, COLOUR, CLASS_OUTPUT]),
            i(59, &[5, 10, CLASS_OUTPUT]),
            i(59, &[8, 11, CLASS_OUTPUT]),
        ]);
        all.extend_from_slice(globals);
        all.extend_from_slice(functions);
        all.extend([i(54, &[VOID, MAIN, 0, 2]), i(248, &[ENTRY_BLOCK])]);
        all.extend_from_slice(body);
        all.extend([i(62, &[COLOUR, 15]), i(62, &[10, 15]), i(62, &[11, 17]), i(253, &[]), i(56, &[])]);
        let mut words = vec![0x0723_0203, 0x0001_0000, 0, 256, 0];
        words.extend(all.into_iter().flatten());
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn refused(heads: &[Vec<u32>], globals: &[Vec<u32>], functions: &[Vec<u32>], body: &[Vec<u32>]) -> &'static str {
        admit(&stage(heads, globals, functions, body)).expect_err("admitted")
    }

    /// A block of one array of four vec4 at `set`, as the game's own
    /// numbers are: the struct is FREE, the variable FREE + 4.
    fn block(set: u32, class: u32) -> (Vec<Vec<u32>>, Vec<Vec<u32>>) {
        let heads = vec![
            i(71, &[FREE, 2]),
            i(72, &[FREE, 0, 35, 0]),
            i(71, &[FREE + 1, 6, 16]),
            i(71, &[FREE + 4, 34, set]),
            i(71, &[FREE + 4, 33, 0]),
        ];
        let globals = vec![
            i(28, &[FREE + 1, V4, FOUR_U]),
            i(30, &[FREE, FREE + 1]),
            i(32, &[FREE + 3, class, FREE]),
            i(59, &[FREE + 3, FREE + 4, class]),
            i(32, &[FREE + 5, class, FLOAT]),
        ];
        (heads, globals)
    }

    #[test]
    fn the_smallest_stage_is_admitted_and_its_own_numbers_are_read_by_constant_indices() {
        let bytes = stage(&[], &[], &[], &[]);
        assert_eq!(admit(&bytes).unwrap().len(), bytes.len() / 4);
        // own[3].w, read and added to itself.
        let (heads, globals) = block(3, CLASS_UNIFORM);
        let three = i(43, &[UINT, FREE + 6, 3]);
        let read = [
            i(65, &[FREE + 5, FREE + 7, FREE + 4, ZERO_U, FREE + 6, FREE + 6]),
            i(61, &[FLOAT, FREE + 8, FREE + 7]),
            i(129, &[FLOAT, FREE + 9, FREE + 8, FREE + 8]),
            i(12, &[FLOAT, FREE + 10, GLSL, 8, FREE + 9]),
        ];
        let globals: Vec<_> = globals.into_iter().chain([three]).collect();
        admit(&stage(&heads, &globals, &[], &read)).unwrap();
    }

    #[test]
    fn a_stage_that_is_not_a_module_is_refused() {
        assert_eq!(admit(&[0; 16]), Err("stage: not SPIR-V"));
        assert_eq!(admit(&vec![0; MAX_STAGE_BYTES + 4]), Err("stage: too long"));
        let good = stage(&[], &[], &[], &[]);
        let mut other = good.clone();
        other[4] = 1; // another version
        assert_eq!(admit(&other), Err("stage: not SPIR-V 1.0"));
        let mut cut = good.clone();
        cut.truncate(good.len() - 4);
        assert_eq!(admit(&cut), Err("stage: a function without an end"));
        // The first instruction says it is longer than the module.
        let mut long = good.clone();
        long[22..24].copy_from_slice(&[0xff, 0x7f]);
        assert_eq!(admit(&long), Err("stage: a broken instruction"));
        let mut ids = good;
        ids[12..16].copy_from_slice(&(MAX_IDS + 1).to_le_bytes());
        assert_eq!(admit(&ids), Err("stage: too many ids"));
    }

    #[test]
    fn a_stage_that_could_run_without_end_is_refused() {
        // A branch back to the block it is in, with and without saying so.
        assert_eq!(refused(&[], &[], &[], &[i(249, &[ENTRY_BLOCK])]), "stage: a loop");
        assert_eq!(refused(&[], &[], &[], &[i(246, &[FREE, FREE + 1, 0])]), "stage: a loop");
        // Forward is taken.
        admit(&stage(&[], &[], &[], &[i(249, &[FREE]), i(248, &[FREE])])).unwrap();
        // To a block of another function is not forward.
        assert_eq!(refused(&[], &[], &[], &[i(249, &[FREE + 9])]), "stage: a loop");
        // A function that calls itself, called by main.
        let own = [
            i(54, &[VOID, FREE, 0, 2]),
            i(248, &[FREE + 1]),
            i(57, &[VOID, FREE + 2, FREE]),
            i(253, &[]),
            i(56, &[]),
        ];
        assert_eq!(refused(&[], &[], &own, &[i(57, &[VOID, FREE + 3, FREE])]), "stage: a function that calls itself");
        assert_eq!(refused(&[], &[], &[], &[i(57, &[VOID, FREE + 3, FREE])]), "stage: a call of what is no function");
        // Twelve functions, each calling the one before it twice, are
        // 4,095 calls of five instructions from main.
        let mut chain = Vec::new();
        for n in 0..12 {
            let id = FREE + 10 * n;
            chain.push(i(54, &[VOID, id, 0, 2]));
            chain.push(i(248, &[id + 1]));
            if n > 0 {
                chain.push(i(57, &[VOID, id + 2, id - 10]));
                chain.push(i(57, &[VOID, id + 3, id - 10]));
            }
            chain.push(i(253, &[]));
            chain.push(i(56, &[]));
        }
        let call = |n: u32| [i(57, &[VOID, FREE + 200, FREE + 10 * n])];
        assert_eq!(refused(&[], &[], &chain, &call(11)), "stage: too much work for a pixel");
        admit(&stage(&[], &[], &chain, &call(8))).unwrap();
    }

    #[test]
    fn work_is_counted_at_every_call_and_not_once_a_function() {
        // One function of four instructions, called from main over and
        // over: each call is its own instruction and the callee's four.
        let callee = [i(54, &[VOID, FREE, 0, 2]), i(248, &[FREE + 1]), i(253, &[]), i(56, &[])];
        let calling = |times: u32| {
            let body: Vec<Vec<u32>> = (0..times).map(|n| i(57, &[VOID, FREE + 2 + n, FREE])).collect();
            let mut bytes = stage(&[], &[], &callee, &body);
            // Room for the calls' ids.
            bytes[12..16].copy_from_slice(&4096u32.to_le_bytes());
            admit(&bytes)
        };
        assert_eq!(calling(2000).unwrap_err(), "stage: too much work for a pixel");
        assert_eq!(calling(820).unwrap_err(), "stage: too much work for a pixel");
        calling(800).unwrap();
    }

    #[test]
    fn a_stage_that_reaches_past_its_interface_is_refused() {
        // A store to the game's own numbers.
        let (heads, globals) = block(3, CLASS_UNIFORM);
        let chain = i(65, &[FREE + 5, FREE + 7, FREE + 4, ZERO_U, ZERO_U, ZERO_U]);
        let store = [chain.clone(), i(62, &[FREE + 7, ONE])];
        assert_eq!(refused(&heads, &globals, &[], &store), "stage: a store to memory that is not its own");
        // The same through a chain that says it is the function's own.
        let mut lying = globals.clone();
        lying.push(i(32, &[FREE + 6, CLASS_FUNCTION, FLOAT]));
        let store = [i(65, &[FREE + 6, FREE + 7, FREE + 4, ZERO_U, ZERO_U, ZERO_U]), i(62, &[FREE + 7, ONE])];
        assert_eq!(refused(&heads, &lying, &[], &store), "stage: a chain that changes its storage class");
        // The fifth of four, and an index that is worked out.
        let past = [i(65, &[FREE + 5, FREE + 7, FREE + 4, ZERO_U, FOUR_U, ZERO_U])];
        assert_eq!(refused(&heads, &globals, &[], &past), "stage: an index out of range");
        let worked = [
            i(124, &[UINT, FREE + 8, ONE]),
            i(65, &[FREE + 5, FREE + 7, FREE + 4, ZERO_U, FREE + 8, ZERO_U]),
        ];
        assert_eq!(refused(&heads, &globals, &[], &worked), "stage: an index or length that is not a constant");
        // A block where the interface has none, and one larger than its buffer.
        let (heads, globals) = block(2, CLASS_UNIFORM);
        assert_eq!(refused(&heads, &globals, &[], &[]), "stage: a variable the interface has none of");
        let (mut heads, globals) = block(3, CLASS_UNIFORM);
        heads[1] = i(72, &[FREE, 0, 35, 16]);
        assert_eq!(refused(&heads, &globals, &[], &[]), "stage: an interface variable of another type or size");
        // The same block twice.
        let (heads, mut globals) = block(3, CLASS_UNIFORM);
        globals.push(i(59, &[FREE + 3, FREE + 9, CLASS_UNIFORM]));
        let mut heads = heads;
        heads.extend([i(71, &[FREE + 9, 34, 3]), i(71, &[FREE + 9, 33, 0])]);
        assert_eq!(refused(&heads, &globals, &[], &[]), "stage: an interface variable twice");
        // Memory of its own outside its functions, and a built-in.
        let private = [i(32, &[FREE, 6, FLOAT]), i(59, &[FREE, FREE + 1, 6])];
        assert_eq!(refused(&[], &private, &[], &[]), "stage: a variable of a storage class the interface has none of");
        assert_eq!(refused(&[i(71, &[COLOUR, 11, 22])], &[], &[], &[]), "stage: a decoration the interface has none of");
        // An output of another type: colour as two unsigned numbers.
        let bytes = stage(&[], &[], &[], &[]);
        let words: Vec<u32> = bytes.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let at = words.windows(4).position(|w| w == i(59, &[5, COLOUR, CLASS_OUTPUT])).unwrap();
        let mut changed = words.clone();
        changed[at + 1] = 8;
        let changed: Vec<u8> = changed.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(admit(&changed), Err("stage: an interface variable of another type or size"));
        // And one that is missing: its variable and the store to it are cut out.
        let mut missing = words;
        for gone in [i(59, &[8, 11, CLASS_OUTPUT]), i(62, &[11, 17])] {
            let at = missing.windows(gone.len()).position(|w| w == gone).unwrap();
            missing.drain(at..at + gone.len());
        }
        let missing: Vec<u8> = missing.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert_eq!(admit(&missing), Err("stage: an output is missing"));
    }

    #[test]
    fn a_stage_with_an_instruction_outside_the_list_is_refused() {
        let outside = "stage: an instruction the interface has none of";
        // Integer division, a copy of memory, a dynamic component, an undefined value.
        for op in [135, 134, 139, 63, 77, 1, 83, 60] {
            assert_eq!(refused(&[], &[], &[], &[i(op, &[UINT, FREE, ZERO_U, ZERO_U])]), outside, "op {op}");
        }
        assert_eq!(refused(&[], &[], &[], &[i(252, &[])]), "stage: a discard");
        assert_eq!(refused(&[i(17, &[2])], &[], &[], &[]), "stage: a capability beyond Shader");
        assert_eq!(refused(&[i(10, &name("SPV_KHR_storage_buffer_storage_class"))], &[], &[], &[]), outside);
        // A GLSL function that writes through a pointer (Modf), and
        // another set's.
        let modf = [i(12, &[FLOAT, FREE, GLSL, 35, ONE, COLOUR])];
        assert_eq!(refused(&[], &[], &[], &modf), "stage: a function the interface has none of");
        let other = [i(12, &[FLOAT, FREE, MAIN, 8, ONE])];
        assert_eq!(refused(&[], &[], &[], &other), "stage: a function the interface has none of");
        // A pointer that is the result of a choice.
        let chosen = [i(169, &[5, FREE, ZERO_U, COLOUR, 10])];
        assert_eq!(refused(&[], &[], &[], &chosen), "stage: a pointer made by other than a variable or a chain");
        // An id made twice.
        let twice = [i(129, &[FLOAT, ONE, ONE, ONE])];
        assert_eq!(refused(&[], &[], &[], &twice), "stage: an id out of range or made twice");
        // A 64-bit float.
        assert_eq!(refused(&[], &[i(22, &[FREE, 64])], &[], &[]), "stage: a type the interface has none of");
    }
}
