use super::*;
use crate::tier3_rdna4::{frame::plan, shader};
use aqueduct_gpu::{frame::FrameBuilder, Tier2ComputeStateBlob};
use atrium_gpu_app::CodeHeader;

const STAGES: [RetainedStage; 3] = [
    RetainedStage::Integrate,
    RetainedStage::Expose,
    RetainedStage::PublishColour,
];
pub(in crate::tier3_rdna4) const BYTES: u32 = 8288 + 80 * 60 * 32;
const VA: u64 = 0x1_0000_0000;

pub(in crate::tier3_rdna4) fn pipelines() -> HashMap<ResourceId, Pipeline> {
    STAGES
        .into_iter()
        .zip(10..)
        .map(|(stage, id)| {
            (
                ResourceId(id),
                Pipeline {
                    code: id - 10,
                    access: Access::Retained(stage),
                    num_workgroups: false,
                },
            )
        })
        .collect()
}

pub(in crate::tier3_rdna4) fn commands() -> Vec<(FrameOp, Vec<u32>)> {
    use FrameOp::*;
    let mut cmds = vec![(BindDescriptors, vec![0, 1, 0, 7, 19, 0, 0, 16, 0, BYTES, 0])];
    for id in 10..13 {
        if id != 10 {
            cmds.push((PipelineBarrier, BETWEEN.to_vec()));
        }
        cmds.push((BindPipeline, vec![id]));
        cmds.push((Dispatch, vec![10, 8, 1]));
    }
    cmds.push((PipelineBarrier, PUBLISH.to_vec()));
    cmds
}

pub(in crate::tier3_rdna4) fn encode(cmds: &[(FrameOp, Vec<u32>)]) -> Vec<u8> {
    let mut f = FrameBuilder::new(MAX_FRAME);
    for (op, words) in cmds {
        f.push(
            *op,
            &words
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<_>>(),
        )
        .unwrap();
    }
    f.into_buf()
}

pub(in crate::tier3_rdna4) fn resolve(cmds: &[(FrameOp, Vec<u32>)]) -> Result<Frame, String> {
    decode(&encode(cmds), &pipelines(), |id| {
        (id == ResourceId(19)).then_some(Address {
            va: VA,
            size: BYTES + 16,
        })
    })?
    .ok_or_else(|| "missing retained frame".into())
}

pub(in crate::tier3_rdna4) fn header() -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    for (word, value) in [(0, 80), (1, 60), (2, 2), (3, 1), (7, 1f32.to_bits())] {
        h[word * 4..word * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    h
}

#[test]
fn checked_window_work_and_pass_order_precede_submit() {
    let cmds = commands();
    let f = resolve(&cmds).unwrap();
    let h = header();
    let records = f.records(&h).unwrap();
    assert_eq!(f.window.buffer, ResourceId(19));
    assert_eq!(f.window.offset, 16);
    let expected: Vec<_> = (0..3)
        .flat_map(|slot| {
            [
                record(f6::BIND_CODE, &[slot]),
                record(f6::USER_DATA, &[2, 16, 1]),
                record(f6::DISPATCH, &[10, 8, 1, 0, 0, 0]),
                record(f6::BARRIER, &[]),
            ]
        })
        .flatten()
        .collect();
    assert_eq!(records, expected);
    let mut short = cmds.clone();
    short[0].1[9] -= 1;
    assert!(resolve(&short).unwrap().records(&h).is_err());
    let mut whole = cmds.clone();
    whole[0].1[9..].fill(u32::MAX);
    assert_eq!(resolve(&whole).unwrap().records(&h).unwrap(), records);
    for (word, value) in [
        (0, 0),
        (0, 1025),
        (1, 65),
        (2, 129),
        (3, 65),
        (7, f32::NAN.to_bits()),
    ] {
        let mut bad = h;
        bad[word * 4..word * 4 + 4].copy_from_slice(&value.to_le_bytes());
        assert!(f.records(&bad).is_err());
    }
    let mut heavy = h;
    heavy[8..12].copy_from_slice(&128u32.to_le_bytes());
    heavy[12..16].copy_from_slice(&64u32.to_le_bytes());
    assert!(f.records(&heavy).is_err());
    for (op, word, value) in [
        (0, 4, 20),
        (0, 7, 12),
        (3, 4, 0),
        (4, 0, 12),
        (5, 0, 11),
        (9, 4, 0),
    ] {
        let mut bad = cmds.clone();
        bad[op].1[word] = value;
        assert!(resolve(&bad).is_err());
    }
    for i in [3, 6, 9] {
        let mut bad = cmds.clone();
        bad.remove(i);
        assert!(resolve(&bad).is_err());
    }
    let mut extra = cmds.clone();
    extra.push((FrameOp::Dispatch, vec![1, 1, 1]));
    assert!(resolve(&extra).is_err());
    let mut mixed = vec![(FrameOp::BindPipeline, vec![99])];
    mixed.extend(cmds);
    let mut p = pipelines();
    p.insert(
        ResourceId(99),
        Pipeline {
            code: 99,
            access: Access::Store(4),
            num_workgroups: false,
        },
    );
    assert!(plan(&encode(&mixed), &p, |_| Some(Address {
        va: VA,
        size: BYTES + 16
    }))
    .is_err());
}

#[test]
fn retained_admission_requires_the_exact_integrator_and_state() {
    let bytes = include_bytes!("../../../../fresco-vulkan/shaders/physical.v11.comp.spv");
    let state = Tier2ComputeStateBlob {
        local_size_x: 8,
        local_size_y: 8,
        local_size_z: 1,
        ssbo_binding_count: 1,
        ..Default::default()
    };
    let kernel = shader::compile(bytes, &state).unwrap();
    assert_eq!(kernel.access, Access::Retained(RetainedStage::Integrate));
    let (header, _) = CodeHeader::parse(&kernel.code).unwrap();
    assert_eq!(header.threads, [8, 8, 1]);
    let mut changed = bytes.to_vec();
    changed[8] ^= 1;
    assert!(shader::compile(&changed, &state).is_err());
    assert!(shader::compile(
        bytes,
        &Tier2ComputeStateBlob {
            local_size_x: 1,
            ..state
        }
    )
    .is_err());
}
