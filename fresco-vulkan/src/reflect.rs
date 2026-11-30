//! Minimal SPIR-V reflection — descriptor bindings only.
//!
//! Replaces the hardcoded `create_*_set_layout` paths from step 4: the
//! shader IS the source of truth for which (set, binding) slots exist
//! and what descriptor type each one is. New bundles with novel
//! binding shapes "just work" without a renderer-side OpKind enum.
//!
//! We parse the SPIR-V word stream by hand because we only need a
//! tiny slice of the grammar (~5 opcodes, 2 decorations, 3 storage
//! classes). Pulling in `rspirv` for that would be more dependency
//! than reflection.
//!
//! Limitations:
//!   - One descriptor per binding (no arrays). Easy to extend by
//!     reading OpTypeArray's length.
//!   - Stage flags are caller-provided (which shader did this SPIR-V
//!     come from); we don't try to infer from OpEntryPoint, since the
//!     caller already knows whether they're loading compute / vert /
//!     frag.
//!   - Assumes modern Vulkan SPIR-V (StorageBuffer storage class for
//!     SSBOs, not the legacy Uniform + BufferBlock decoration). True
//!     for glslangValidator with --target-env vulkan1.3 (what the
//!     pre-Slang `bundles/*/build.sh` ran) AND for slangc with
//!     `-target spirv` (no `-profile glsl_460` — that flag would
//!     force the legacy encoding).

use std::collections::HashMap;

use anyhow::{anyhow, bail, Result};
use ash::vk;

const SPIRV_MAGIC: u32 = 0x0723_0203;

/* SPIR-V opcodes we recognise. */
const OP_TYPE_IMAGE:           u32 = 25;
const OP_TYPE_SAMPLED_IMAGE:   u32 = 27;
const OP_TYPE_POINTER:         u32 = 32;
const OP_VARIABLE:             u32 = 59;
const OP_DECORATE:             u32 = 71;

/* SPIR-V Decoration enum values. */
const DECORATION_BUFFER_BLOCK:   u32 = 3;
const DECORATION_BINDING:        u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;

/* SPIR-V StorageClass enum values. */
const STORAGE_UNIFORM_CONSTANT: u32 = 0;
const STORAGE_UNIFORM:          u32 = 2;
const STORAGE_STORAGE_BUFFER:   u32 = 12;

/// One descriptor binding found in a shader.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReflectedBinding {
    pub set:     u32,
    pub binding: u32,
    pub ty:      vk::DescriptorType,
}

/// Parse the SPIR-V word stream and extract every (set, binding) used
/// by an OpVariable. Stage flags are not included here — see
/// `merge_for_layout` for the per-set merge that combines bindings
/// across compute / vertex / fragment.
pub fn reflect(spirv: &[u32]) -> Result<Vec<ReflectedBinding>> {
    if spirv.len() < 5 || spirv[0] != SPIRV_MAGIC {
        bail!("not a SPIR-V binary (bad magic)");
    }

    /* First pass: collect decorations + type info indexed by result-id. */
    let mut decor_set:        HashMap<u32, u32> = HashMap::new();
    let mut decor_binding:    HashMap<u32, u32> = HashMap::new();
    let mut buffer_block_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    /* id → (storage_class, pointee_type_id) */
    let mut pointers:      HashMap<u32, (u32, u32)> = HashMap::new();
    /* id → ptr_type_id; storage_class read from the pointer type. */
    let mut variables:     HashMap<u32, u32> = HashMap::new();
    let mut sampled_image_ids: std::collections::HashSet<u32> =
        std::collections::HashSet::new();
    let mut storage_image_ids: std::collections::HashSet<u32> =
        std::collections::HashSet::new();

    let mut i = 5;  /* skip 5-word header */
    while i < spirv.len() {
        let word = spirv[i];
        let op   = word & 0xFFFF;
        let wc   = (word >> 16) as usize;
        if wc == 0 || i + wc > spirv.len() {
            bail!("malformed SPIR-V instruction at word {i}");
        }
        let operands = &spirv[i + 1 .. i + wc];

        match op {
            OP_DECORATE if operands.len() >= 2 => {
                let target = operands[0];
                let decor  = operands[1];
                if decor == DECORATION_BUFFER_BLOCK {
                    buffer_block_ids.insert(target);
                } else if operands.len() >= 3 {
                    let literal = operands[2];
                    match decor {
                        DECORATION_DESCRIPTOR_SET => { decor_set.insert(target, literal); }
                        DECORATION_BINDING        => { decor_binding.insert(target, literal); }
                        _ => {}
                    }
                }
            }
            OP_TYPE_POINTER if operands.len() == 3 => {
                /* operands: result_id, storage_class, pointee_type_id */
                pointers.insert(operands[0], (operands[1], operands[2]));
            }
            OP_VARIABLE if operands.len() >= 3 => {
                /* operands: result_type_id (= a pointer type), result_id, storage_class, [initializer] */
                variables.insert(operands[1], operands[0]);
            }
            OP_TYPE_SAMPLED_IMAGE if !operands.is_empty() => {
                /* result_id is operands[0]; we don't care about the
                 * inner image type for descriptor selection. */
                sampled_image_ids.insert(operands[0]);
            }
            OP_TYPE_IMAGE if operands.len() >= 7 => {
                /* OpTypeImage: result_id, sampled_type, dim, depth, arrayed, ms, sampled, ...
                 * sampled == 2 denotes a storage image (without sampler). */
                if operands[6] == 2 {
                    storage_image_ids.insert(operands[0]);
                } else {
                    sampled_image_ids.insert(operands[0]);
                }
            }
            OP_TYPE_IMAGE if !operands.is_empty() => {
                storage_image_ids.insert(operands[0]);
            }
            _ => {}
        }
        i += wc;
    }

    /* Second pass: for each variable that has both (set, binding)
     * decorations, resolve descriptor type via its pointer's storage
     * class + pointee. */
    let mut out: Vec<ReflectedBinding> = Vec::new();
    for (&var_id, &ptr_type_id) in &variables {
        let (Some(&set), Some(&binding)) =
            (decor_set.get(&var_id), decor_binding.get(&var_id))
        else { continue };

        let (storage_class, pointee) = pointers.get(&ptr_type_id)
            .copied()
            .ok_or_else(|| anyhow!(
                "OpVariable id={var_id} references unknown pointer type id={ptr_type_id}"))?;

        let ty = match storage_class {
            STORAGE_STORAGE_BUFFER => vk::DescriptorType::STORAGE_BUFFER,
            STORAGE_UNIFORM => {
                if buffer_block_ids.contains(&pointee) {
                    vk::DescriptorType::STORAGE_BUFFER
                } else {
                    vk::DescriptorType::UNIFORM_BUFFER
                }
            }
            STORAGE_UNIFORM_CONSTANT => {
                if storage_image_ids.contains(&pointee) {
                    vk::DescriptorType::STORAGE_IMAGE
                } else if sampled_image_ids.contains(&pointee) {
                    vk::DescriptorType::COMBINED_IMAGE_SAMPLER
                } else {
                    vk::DescriptorType::COMBINED_IMAGE_SAMPLER
                }
            }
            _ => continue,  /* not a descriptor — skip (Input/Output/etc.) */
        };

        out.push(ReflectedBinding { set, binding, ty });
    }

    /* Sort for deterministic output (same shader → same layout). */
    out.sort_by_key(|b| (b.set, b.binding));
    Ok(out)
}

/// Merge multiple shaders' reflected bindings into a single per-set
/// layout, OR-ing stage flags wherever the same (set, binding) appears
/// in more than one shader (e.g. an InstanceBuf bound by both compute
/// and the vertex stage of the render pipeline).
///
/// For the POC every op uses set=0; we just return the bindings for
/// that set. Multi-set support is a one-line change once a bundle
/// needs it.
pub fn build_set_layout_bindings(
    inputs: &[(Vec<ReflectedBinding>, vk::ShaderStageFlags)],
    set:    u32,
) -> Vec<vk::DescriptorSetLayoutBinding<'static>> {
    /* (binding) → (ty, stages) */
    let mut by_binding: HashMap<u32, (vk::DescriptorType, vk::ShaderStageFlags)>
        = HashMap::new();
    for (bindings, stages) in inputs {
        for b in bindings {
            if b.set != set { continue; }
            by_binding.entry(b.binding)
                .and_modify(|(_ty, s)| *s |= *stages)
                .or_insert((b.ty, *stages));
        }
    }
    let mut keys: Vec<u32> = by_binding.keys().copied().collect();
    keys.sort();
    keys.into_iter().map(|binding| {
        let (ty, stages) = by_binding[&binding];
        vk::DescriptorSetLayoutBinding::default()
            .binding(binding)
            .descriptor_count(1)
            .descriptor_type(ty)
            .stage_flags(stages)
    }).collect()
}

/// Convenience: does this shader's reflected set contain a sampler
/// binding? Available for future use in `OpFrameResources` to drop
/// the OpKind switch when buffer-sizing also migrates.
#[allow(dead_code)]
pub fn has_sampler(bindings: &[ReflectedBinding]) -> bool {
    bindings.iter().any(|b| b.ty == vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spv_inst(op: u32, ops: &[u32]) -> Vec<u32> {
        let wc = (ops.len() + 1) as u32;
        let mut v = vec![(wc << 16) | op];
        v.extend_from_slice(ops);
        v
    }

    #[test]
    fn reflect_distinguishes_storage_image_and_buffer_block() {
        // Minimal SPIR-V word stream exercising OpTypeImage(sampled=2 -> STORAGE_IMAGE),
        // OpTypeImage(sampled=1 -> COMBINED_IMAGE_SAMPLER via OpTypeSampledImage),
        // StorageClass::Uniform + BufferBlock (-> STORAGE_BUFFER), and
        // StorageClass::Uniform without BufferBlock (-> UNIFORM_BUFFER).
        let mut w = vec![SPIRV_MAGIC, 0x0001_0300, 0, 64, 0];
        // Decorate var ids (set=0, binding=0..3) and BufferBlock on struct id=10.
        w.extend(spv_inst(OP_DECORATE, &[10, DECORATION_BUFFER_BLOCK]));
        for (var, bind) in [(30, 0), (31, 1), (32, 2), (33, 3)] {
            w.extend(spv_inst(OP_DECORATE, &[var, DECORATION_DESCRIPTOR_SET, 0]));
            w.extend(spv_inst(OP_DECORATE, &[var, DECORATION_BINDING, bind]));
        }
        // Types: id 1 = void/u32 placeholder; id 10,11 = structs; 12 = OpTypeImage(sampled=2);
        // 13 = OpTypeImage(sampled=1); 14 = OpTypeSampledImage(13).
        w.extend(spv_inst(OP_TYPE_IMAGE, &[12, 1, 1, 0, 0, 0, 2, 0]));
        w.extend(spv_inst(OP_TYPE_IMAGE, &[13, 1, 1, 0, 0, 0, 1, 0]));
        w.extend(spv_inst(OP_TYPE_SAMPLED_IMAGE, &[14, 13]));
        // Pointers: 20..23
        w.extend(spv_inst(OP_TYPE_POINTER, &[20, STORAGE_UNIFORM, 10]));
        w.extend(spv_inst(OP_TYPE_POINTER, &[21, STORAGE_UNIFORM, 11]));
        w.extend(spv_inst(OP_TYPE_POINTER, &[22, STORAGE_UNIFORM_CONSTANT, 12]));
        w.extend(spv_inst(OP_TYPE_POINTER, &[23, STORAGE_UNIFORM_CONSTANT, 14]));
        // Variables: 30..33
        w.extend(spv_inst(OP_VARIABLE, &[20, 30, STORAGE_UNIFORM]));
        w.extend(spv_inst(OP_VARIABLE, &[21, 31, STORAGE_UNIFORM]));
        w.extend(spv_inst(OP_VARIABLE, &[22, 32, STORAGE_UNIFORM_CONSTANT]));
        w.extend(spv_inst(OP_VARIABLE, &[23, 33, STORAGE_UNIFORM_CONSTANT]));

        let reflected = reflect(&w).unwrap();
        assert_eq!(
            reflected,
            vec![
                ReflectedBinding { set: 0, binding: 0, ty: vk::DescriptorType::STORAGE_BUFFER },
                ReflectedBinding { set: 0, binding: 1, ty: vk::DescriptorType::UNIFORM_BUFFER },
                ReflectedBinding { set: 0, binding: 2, ty: vk::DescriptorType::STORAGE_IMAGE },
                ReflectedBinding { set: 0, binding: 3, ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER },
            ]
        );
    }
}
