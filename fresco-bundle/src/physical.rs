//! Immutable host fixture profile. The worker accepts only the two reviewed
//! compute modules. General vendor shader admission has a separate device gate.
use crate::BundleScope;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{self, Read};

const LIMIT: usize = 2 * 65536 + 4096 + 16;
pub const MAX_AUTHORIZED_OPS: usize = 64;
const NEGOTIATE_REQUEST_LEN: usize = 32 + 4 + 4;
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

    /// Build a scope-tagged descriptor for registration in a connection's
    /// generation-local operation table.
    pub fn descriptor(&self, scope: BundleScope) -> PhysicalOpDescriptor {
        PhysicalOpDescriptor {
            digest: self.digest,
            name: self.name.clone(),
            operation: self.operation,
            schema: self.schema,
            scope,
        }
    }
}

/// Scope-tagged descriptor for one authorized physical operation artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalOpDescriptor {
    pub digest: [u8; 32],
    pub name: String,
    pub operation: u32,
    pub schema: u32,
    pub scope: BundleScope,
}

impl PhysicalOpDescriptor {
    pub fn new(
        digest: [u8; 32],
        name: impl Into<String>,
        operation: u32,
        schema: u32,
        scope: BundleScope,
    ) -> Result<Self, PhysicalOpError> {
        let name = name.into();
        if operation == 0
            || schema == 0
            || name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            return Err(PhysicalOpError::InvalidDescriptor);
        }
        Ok(Self {
            digest,
            name,
            operation,
            schema,
            scope,
        })
    }

    pub fn negotiate_request(&self) -> [u8; NEGOTIATE_REQUEST_LEN] {
        let mut req = [0u8; NEGOTIATE_REQUEST_LEN];
        req[..32].copy_from_slice(&self.digest);
        req[32..36].copy_from_slice(&self.operation.to_le_bytes());
        req[36..40].copy_from_slice(&self.schema.to_le_bytes());
        req
    }
}

/// Connection- and generation-bound operation handle derived during negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhysicalBinding {
    pub key: [u8; 32],
    pub owner_token: [u8; 16],
    pub generation: u64,
    pub digest: [u8; 32],
    pub operation: u32,
    pub schema: u32,
    pub scope: BundleScope,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PhysicalOpError {
    #[error("worker generation must be non-zero")]
    InvalidGeneration,
    #[error("invalid physical operation descriptor")]
    InvalidDescriptor,
    #[error("authorized operation table capacity exceeded")]
    Capacity,
    #[error(
        "ambiguous physical operation {operation:#x}: existing schema {existing_schema} conflicts with schema {conflicting_schema}"
    )]
    AmbiguousOperation {
        operation: u32,
        existing_digest: [u8; 32],
        conflicting_digest: [u8; 32],
        existing_schema: u32,
        conflicting_schema: u32,
    },
    #[error("duplicate physical artifact digest")]
    DuplicateArtifact { digest: [u8; 32] },
    #[error("invalid negotiation request framing")]
    InvalidRequest,
    #[error("operation or artifact is not authorized for this title")]
    Unauthorized,
    #[error("submission connection token does not match this worker")]
    WrongConnection,
    #[error("submission generation is stale for this worker")]
    StaleGeneration,
    #[error("operation was not negotiated on this generation")]
    NotNegotiated,
}

/// Per-connection, per-generation operation table derived exclusively from
/// the worker's authorized artifact set. Never merges a global last-loaded table.
pub struct PhysicalOpTable {
    owner_token: [u8; 16],
    generation: u64,
    descriptors: Vec<PhysicalOpDescriptor>,
    by_operation: BTreeMap<u32, usize>,
    negotiated: BTreeMap<u32, PhysicalBinding>,
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl PhysicalOpTable {
    pub fn new(owner_token: [u8; 16], generation: u64) -> Result<Self, PhysicalOpError> {
        if generation == 0 {
            return Err(PhysicalOpError::InvalidGeneration);
        }
        Ok(Self {
            owner_token,
            generation,
            descriptors: Vec::new(),
            by_operation: BTreeMap::new(),
            negotiated: BTreeMap::new(),
        })
    }

    pub fn owner_token(&self) -> [u8; 16] {
        self.owner_token
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Register one authorized artifact for this connection/generation.
    /// Colliding operation numbers (whether same or different schema/scope)
    /// are rejected without modifying the existing table.
    pub fn register(&mut self, descriptor: PhysicalOpDescriptor) -> Result<(), PhysicalOpError> {
        if self.descriptors.len() >= MAX_AUTHORIZED_OPS {
            return Err(PhysicalOpError::Capacity);
        }
        if descriptor.operation == 0 || descriptor.schema == 0 || descriptor.name.is_empty() {
            return Err(PhysicalOpError::InvalidDescriptor);
        }
        if let Some(&idx) = self.by_operation.get(&descriptor.operation) {
            let existing = &self.descriptors[idx];
            return Err(PhysicalOpError::AmbiguousOperation {
                operation: descriptor.operation,
                existing_digest: existing.digest,
                conflicting_digest: descriptor.digest,
                existing_schema: existing.schema,
                conflicting_schema: descriptor.schema,
            });
        }
        if self.descriptors.iter().any(|d| d.digest == descriptor.digest) {
            return Err(PhysicalOpError::DuplicateArtifact {
                digest: descriptor.digest,
            });
        }
        let idx = self.descriptors.len();
        let op = descriptor.operation;
        self.descriptors.push(descriptor);
        self.by_operation.insert(op, idx);
        Ok(())
    }

    /// Discover only the operations authorized for this connection/generation,
    /// each marked with its applicable `BundleScope`.
    pub fn discover(&self) -> &[PhysicalOpDescriptor] {
        &self.descriptors
    }

    /// Negotiate a connection- and generation-bound handle for an exact
    /// `[digest:32][operation:u32 LE][schema:u32 LE]` request.
    /// Rejects unauthorized digests/ops/schemas without altering prior bindings.
    pub fn negotiate(
        &mut self,
        request: &[u8],
        sha256: impl Fn(&[u8]) -> [u8; 32],
    ) -> Result<PhysicalBinding, PhysicalOpError> {
        if request.len() != NEGOTIATE_REQUEST_LEN {
            return Err(PhysicalOpError::InvalidRequest);
        }
        let digest: [u8; 32] = request
            .get(..32)
            .and_then(|s| s.try_into().ok())
            .ok_or(PhysicalOpError::InvalidRequest)?;
        let operation = u32::from_le_bytes(
            request
                .get(32..36)
                .and_then(|s| s.try_into().ok())
                .ok_or(PhysicalOpError::InvalidRequest)?,
        );
        let schema = u32::from_le_bytes(
            request
                .get(36..40)
                .and_then(|s| s.try_into().ok())
                .ok_or(PhysicalOpError::InvalidRequest)?,
        );
        let Some(&idx) = self.by_operation.get(&operation) else {
            return Err(PhysicalOpError::Unauthorized);
        };
        let entry = &self.descriptors[idx];
        if entry.digest != digest || entry.schema != schema {
            return Err(PhysicalOpError::Unauthorized);
        }
        let mut material = Vec::with_capacity(25 + 16 + 8 + NEGOTIATE_REQUEST_LEN);
        material.extend_from_slice(b"Fresco physical binding 1");
        material.extend_from_slice(&self.owner_token);
        material.extend_from_slice(&self.generation.to_le_bytes());
        material.extend_from_slice(request);
        let binding = PhysicalBinding {
            key: sha256(&material),
            owner_token: self.owner_token,
            generation: self.generation,
            digest: entry.digest,
            operation: entry.operation,
            schema: entry.schema,
            scope: entry.scope,
        };
        self.negotiated.insert(operation, binding.clone());
        Ok(binding)
    }

    /// Validate a submission against this worker's connection token, generation,
    /// and negotiated binding table.
    pub fn validate_submission(
        &self,
        owner_token: &[u8; 16],
        generation: u64,
        operation: u32,
        binding_key: &[u8; 32],
    ) -> Result<&PhysicalBinding, PhysicalOpError> {
        if owner_token != &self.owner_token {
            return Err(PhysicalOpError::WrongConnection);
        }
        if generation != self.generation {
            return Err(PhysicalOpError::StaleGeneration);
        }
        let binding = self
            .negotiated
            .get(&operation)
            .ok_or(PhysicalOpError::NotNegotiated)?;
        if !ct_eq_32(&binding.key, binding_key) {
            return Err(PhysicalOpError::Unauthorized);
        }
        Ok(binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_hash(data: &[u8]) -> [u8; 32] {
        // Deterministic keyed mixing for host unit tests (fresco-bundle has no crypto crate).
        let mut out = [0u8; 32];
        let mut acc: u64 = 0xcbf29ce484222325;
        for (i, &b) in data.iter().enumerate() {
            acc = acc.wrapping_mul(0x100000001b3) ^ u64::from(b) ^ (i as u64);
            let slot = i % 32;
            out[slot] = out[slot].wrapping_add((acc & 0xff) as u8).rotate_left(1);
        }
        for (i, byte) in out.iter_mut().enumerate() {
            acc = acc.wrapping_mul(0x100000001b3) ^ (i as u64);
            *byte ^= (acc >> 24) as u8;
        }
        out
    }

    #[test]
    fn public_and_restricted_bundles_claiming_same_op_reject_collision_and_isolate_titles() {
        let public = PhysicalOpDescriptor::new(
            [0x11; 32],
            "org.atrium.fresco.colour",
            0x6001,
            1,
            BundleScope::Public,
        )
        .unwrap();
        let restricted = PhysicalOpDescriptor::new(
            [0x22; 32],
            "com.vendor.preserve",
            0x6001,
            1,
            BundleScope::VendorShared,
        )
        .unwrap();

        // One worker offered both colliding bundles must refuse ambiguity (no last-loaded winner).
        let mut colliding = PhysicalOpTable::new([0xaa; 16], 1).unwrap();
        colliding.register(public.clone()).unwrap();
        assert_eq!(
            colliding.register(restricted.clone()),
            Err(PhysicalOpError::AmbiguousOperation {
                operation: 0x6001,
                existing_digest: [0x11; 32],
                conflicting_digest: [0x22; 32],
                existing_schema: 1,
                conflicting_schema: 1,
            })
        );
        // Existing public registration remained intact.
        assert_eq!(colliding.discover(), &[public.clone()]);

        // Colliding op with a different schema must also be refused.
        let different_schema = PhysicalOpDescriptor::new(
            [0x33; 32],
            "com.vendor.preserve.v2",
            0x6001,
            2,
            BundleScope::TitlePrivate,
        )
        .unwrap();
        assert_eq!(
            colliding.register(different_schema),
            Err(PhysicalOpError::AmbiguousOperation {
                operation: 0x6001,
                existing_digest: [0x11; 32],
                conflicting_digest: [0x33; 32],
                existing_schema: 1,
                conflicting_schema: 2,
            })
        );

        // Two titles with disjoint authorized sets discover and negotiate only their own scope.
        let mut title_public = PhysicalOpTable::new([0x01; 16], 1).unwrap();
        title_public.register(public.clone()).unwrap();
        let mut title_restricted = PhysicalOpTable::new([0x02; 16], 1).unwrap();
        title_restricted.register(restricted.clone()).unwrap();

        assert_eq!(title_public.discover()[0].scope, BundleScope::Public);
        assert_eq!(title_restricted.discover()[0].scope, BundleScope::VendorShared);

        // Public-only title cannot negotiate restricted artifact.
        assert_eq!(
            title_public.negotiate(&restricted.negotiate_request(), test_hash),
            Err(PhysicalOpError::Unauthorized)
        );
        let pub_binding = title_public
            .negotiate(&public.negotiate_request(), test_hash)
            .unwrap();
        let res_binding = title_restricted
            .negotiate(&restricted.negotiate_request(), test_hash)
            .unwrap();
        assert_ne!(pub_binding.key, res_binding.key);

        // Cross-connection and stale-generation submissions fail closed.
        assert_eq!(
            title_public.validate_submission(&[0x01; 16], 1, 0x6001, &res_binding.key),
            Err(PhysicalOpError::Unauthorized)
        );
        assert_eq!(
            title_public.validate_submission(&[0x02; 16], 1, 0x6001, &pub_binding.key),
            Err(PhysicalOpError::WrongConnection)
        );
        assert_eq!(
            title_public.validate_submission(&[0x01; 16], 2, 0x6001, &pub_binding.key),
            Err(PhysicalOpError::StaleGeneration)
        );
        assert_eq!(
            title_public.validate_submission(&[0x01; 16], 1, 0x6001, &pub_binding.key),
            Ok(&pub_binding)
        );
    }
}
