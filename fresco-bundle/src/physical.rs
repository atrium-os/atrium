//! Immutable host fixture profile. The worker accepts only the two reviewed
//! compute modules. General vendor shader admission has a separate device gate.
use serde::Deserialize;
use std::io::{self, Read};

const LIMIT: usize = 2 * 65536 + 4096 + 16;
const EXPOSE: &str = "5ce5ffaa0fe75bd1e391cc864fa43732ee28d00196bff57176af647d06f81d58";
const PRESERVE: &str = "b4ac42285a19a547980ff141836133551b83867227b02d0132361947eedf3879";
const SWIZZLE: &str = "38da3581b79d07bc500554c0029a67d06e706d023c5c1b7374c1948a66d2bb12";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    operation: u32,
    schema: u32,
    passes: [Pass; 2],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pass {
    module: String,
    input: String,
    output: String,
}

/// A worker keeps this immutable object as long as its device pipelines live.
pub struct PhysicalBundle {
    pub digest: [u8; 32],
    pub name: String,
    pub operation: u32,
    pub schema: u32,
    stages: [Vec<u32>; 2],
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or unsupported physical bundle",
    )
}

fn part<'a>(rest: &mut &'a [u8], limit: usize) -> io::Result<&'a [u8]> {
    let (size, tail) = rest.split_at_checked(4).ok_or_else(invalid)?;
    let size = usize::try_from(u32::from_le_bytes(size.try_into().map_err(|_| invalid())?))
        .map_err(|_| invalid())?;
    if size == 0 || size > limit {
        return Err(invalid());
    }
    let (part, next) = tail.split_at_checked(size).ok_or_else(invalid)?;
    *rest = next;
    Ok(part)
}

impl PhysicalBundle {
    /// The expected digest comes from the trusted launch record.
    pub fn read(
        reader: impl Read,
        expected: [u8; 32],
        sha256: impl Fn(&[u8]) -> [u8; 32],
    ) -> io::Result<Self> {
        let mut bytes = Vec::new();
        reader.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT || sha256(&bytes) != expected {
            return Err(invalid());
        }
        let mut rest = bytes.strip_prefix(b"F3X1").ok_or_else(invalid)?;
        let manifest: Manifest = serde_json::from_slice(part(&mut rest, 4096)?)?;
        if manifest.schema != 1
            || manifest.operation != 0x6001
            || manifest.name.is_empty()
            || manifest.name.len() > 128
            || !manifest
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            return Err(invalid());
        }
        let mut stages = [Vec::new(), Vec::new()];
        let second = match manifest.passes[1].module.as_str() {
            "swizzle" => ("swizzle", "intermediate", "frame", SWIZZLE),
            "preserve" => ("preserve", "intermediate", "frame", PRESERVE),
            _ => return Err(invalid()),
        };
        let plan = [("expose", "scene", "intermediate", EXPOSE), second];
        for ((stage, wanted), words) in manifest.passes.iter().zip(plan).zip(&mut stages) {
            let (module, input, output, digest) = wanted;
            let spv = part(&mut rest, 65536)?;
            let hash: String = sha256(spv).iter().map(|b| format!("{b:02x}")).collect();
            if stage.module != module
                || stage.input != input
                || stage.output != output
                || hash != digest
            {
                return Err(invalid());
            }
            for word in spv.chunks_exact(4) {
                words.push(u32::from_le_bytes(word.try_into().map_err(|_| invalid())?));
            }
        }
        if !rest.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            digest: expected,
            name: manifest.name,
            operation: manifest.operation,
            schema: manifest.schema,
            stages,
        })
    }
    pub fn stages(&self) -> &[Vec<u32>; 2] {
        &self.stages
    }
}
