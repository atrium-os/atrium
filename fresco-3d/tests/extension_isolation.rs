#![cfg(feature = "vulkan-extension")]
//! Host/simulator integration test exercising P1 #3 (title-bounded operation
//! selection) and P1 #4 (per-owner/per-generation device context isolation,
//! budget refusal, and pending-fence loss/recovery) across `fresco-bundle`,
//! `fresco-3d`, and `fresco-vulkan`.

use fresco_3d::{
    AuthorizedOperation, ColourParams, OperationScope, OperationTable, PhysicalCameraParams,
    PhysicalEnvironmentParams, PhysicalSurfaceParams, Session, Snapshot, CAMERA, COLOUR,
    ENVIRONMENT, HEIGHT, SURFACE, WIDTH,
};
use fresco_bundle::{
    physical::{PhysicalOpDescriptor, PhysicalOpError, PhysicalOpTable},
    BundleScope,
};
use fresco_protocol::{encode, mesh::MeshParams, scene_ops::ATRIUM_CORE_MESH, SceneNodeSetPayload};
use fresco_vulkan::{
    physical::{TraceTriangle, TraceView},
    BudgetScope, DeviceBudgetLedger, IsolationError, SimulatedColourMode, SimulatedFenceOutcome,
    SimulatedPhysicalContext,
};
use std::sync::Arc;

fn set_node<T: serde::Serialize>(
    session: &mut Session,
    node_id: u32,
    op_id: u32,
    value: T,
) -> Result<(), &'static str> {
    session.set(&SceneNodeSetPayload {
        node_id,
        op_id,
        params: encode(&value).unwrap(),
    })
}

fn seed_scene(session: &mut Session, radiance: [f32; 3], albedo: [f32; 3]) {
    set_node(
        session,
        1,
        ATRIUM_CORE_MESH,
        MeshParams {
            positions: vec![[0., -1., 0.], [1., -1., 0.], [1., 1., 0.]],
            triangles: vec![[0, 1, 2]],
        },
    )
    .unwrap();
    set_node(
        session,
        2,
        SURFACE,
        PhysicalSurfaceParams {
            mesh: 1,
            reflectance: albedo,
        },
    )
    .unwrap();
    set_node(
        session,
        3,
        ENVIRONMENT,
        PhysicalEnvironmentParams { radiance },
    )
    .unwrap();
    set_node(
        session,
        4,
        CAMERA,
        PhysicalCameraParams {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
        },
    )
    .unwrap();
}

fn snapshot_to_trace(scene: &Snapshot) -> (Vec<TraceTriangle>, TraceView) {
    let mut tris = Vec::new();
    for (mesh, surface) in &scene.surfaces {
        for face in &mesh.triangles {
            tris.push(TraceTriangle {
                vertices: face.map(|i| mesh.positions[usize::from(i)]),
                albedo: surface.reflectance,
            });
        }
    }
    let view = TraceView {
        origin: scene.camera.origin,
        lower_left: scene.camera.lower_left,
        horizontal: scene.camera.horizontal,
        vertical: scene.camera.vertical,
        environment: scene.environment.radiance,
    };
    (tris, view)
}

#[test]
fn two_siblings_enforce_title_boundary_budget_isolation_and_pending_fence_recovery() {
    let owner_a = [0xa1; 16];
    let owner_b = [0xb2; 16];
    let public_digest = [0x11; 32];
    let restricted_digest = [0x22; 32];

    // 1. Verify fresco-bundle PhysicalOpTable rejects colliding public + restricted
    //    artifacts claiming 0x6001/schema 1 (no global last-loaded winner).
    let pub_desc = PhysicalOpDescriptor::new(
        public_digest,
        "org.atrium.fresco.colour",
        COLOUR,
        1,
        BundleScope::Public,
    )
    .unwrap();
    let res_desc = PhysicalOpDescriptor::new(
        restricted_digest,
        "com.vendor.preserve",
        COLOUR,
        1,
        BundleScope::VendorShared,
    )
    .unwrap();
    let mut bundle_table_a = PhysicalOpTable::new(owner_a, 1).unwrap();
    bundle_table_a.register(pub_desc.clone()).unwrap();
    assert_eq!(
        bundle_table_a.register(res_desc.clone()),
        Err(PhysicalOpError::AmbiguousOperation {
            operation: COLOUR,
            existing_digest: public_digest,
            conflicting_digest: restricted_digest,
            existing_schema: 1,
            conflicting_schema: 1,
        })
    );
    // Bundle table binding matches fresco-3d OperationTable binding byte-for-byte.
    let bundle_bind_a1 = bundle_table_a
        .negotiate(&pub_desc.negotiate_request(), aqueduct::cas::hash)
        .unwrap();

    // 2. Build disjoint fresco-3d OperationTables for title A (public) and title B (vendor-shared).
    let pub_op = AuthorizedOperation::new(
        public_digest,
        "org.atrium.fresco.colour",
        COLOUR,
        1,
        OperationScope::Public,
    )
    .unwrap();
    let res_op = AuthorizedOperation::new(
        restricted_digest,
        "com.vendor.preserve",
        COLOUR,
        1,
        OperationScope::VendorShared,
    )
    .unwrap();

    let mut ops_a1 = OperationTable::new(owner_a, 1).unwrap();
    ops_a1.register(pub_op.clone()).unwrap();
    let mut ops_b1 = OperationTable::new(owner_b, 1).unwrap();
    ops_b1.register(res_op.clone()).unwrap();

    assert_eq!(ops_a1.discover()[0].scope, OperationScope::Public);
    assert_eq!(ops_b1.discover()[0].scope, OperationScope::VendorShared);
    assert!(ops_a1.negotiate(&res_op.negotiate_request()).is_err());
    assert!(ops_b1.negotiate(&pub_op.negotiate_request()).is_err());

    let bind_a1 = ops_a1.negotiate(&pub_op.negotiate_request()).unwrap();
    let bind_b1 = ops_b1.negotiate(&res_op.negotiate_request()).unwrap();
    assert_eq!(bind_a1.key, bundle_bind_a1.key);
    assert_ne!(bind_a1.key, bind_b1.key);

    // 3. Create shared DeviceBudgetLedger and per-owner/per-generation device contexts.
    let ledger = Arc::new(DeviceBudgetLedger::new(450_000).unwrap());
    let mut ctx_a1 = SimulatedPhysicalContext::new(
        WIDTH as u32,
        HEIGHT as u32,
        true,
        SimulatedColourMode::Swizzle,
        owner_a,
        1,
        200_000,
        32,
        Arc::clone(&ledger),
    )
    .unwrap();
    let mut ctx_b1 = SimulatedPhysicalContext::new(
        WIDTH as u32,
        HEIGHT as u32,
        true,
        SimulatedColourMode::Preserve,
        owner_b,
        1,
        200_000,
        32,
        Arc::clone(&ledger),
    )
    .unwrap();
    assert_ne!(ctx_a1.context_id(), ctx_b1.context_id());

    // 4. Both A (swizzle) and B (preserve) commit frame 1 via their respective sessions.
    let mut sess_a1 = Session::new_for_connection(4096, owner_a, 1).unwrap();
    sess_a1.bind_operation(bind_a1.clone()).unwrap();
    seed_scene(&mut sess_a1, [0.75, 0.5, 0.25], [0.5, 0.25, 0.75]);
    set_node(
        &mut sess_a1,
        5,
        COLOUR,
        ColourParams {
            binding: bind_a1.key,
            gain: 0.5,
        },
    )
    .unwrap();
    sess_a1
        .commit_for(
            &owner_a,
            1,
            0,
            |snap, gain, _| {
                let (tris, view) = snapshot_to_trace(snap);
                ctx_a1
                    .submit_with_gain(&tris, &view, gain, SimulatedFenceOutcome::Signaled)
                    .map_err(|_| "device")?
                    .wait_and_readback()
                    .map_err(|_| "device")
            },
            |v, _, _, px| {
                assert_eq!(v, 1);
                // Swizzle [B, G, R, 1]
                assert_eq!(
                    px[0],
                    [0.25 * 0.75 * 0.5, 0.5 * 0.25 * 0.5, 0.75 * 0.5 * 0.5, 1.0]
                );
                Ok(())
            },
        )
        .unwrap();

    let mut sess_b1 = Session::new_for_connection(4096, owner_b, 1).unwrap();
    sess_b1.bind_operation(bind_b1.clone()).unwrap();
    seed_scene(&mut sess_b1, [0.25, 0.75, 0.5], [0.5, 0.25, 0.75]);
    set_node(
        &mut sess_b1,
        5,
        COLOUR,
        ColourParams {
            binding: bind_b1.key,
            gain: 0.75,
        },
    )
    .unwrap();
    let mut b_frame1 = Vec::new();
    sess_b1
        .commit_for(
            &owner_b,
            1,
            0,
            |snap, gain, _| {
                let (tris, view) = snapshot_to_trace(snap);
                ctx_b1
                    .submit_with_gain(&tris, &view, gain, SimulatedFenceOutcome::Signaled)
                    .map_err(|_| "device")?
                    .wait_and_readback()
                    .map_err(|_| "device")
            },
            |v, _, _, px| {
                assert_eq!(v, 1);
                // Preserve [R, G, B, 1]
                assert_eq!(
                    px[0],
                    [0.25 * 0.5 * 0.75, 0.75 * 0.25 * 0.75, 0.5 * 0.75 * 0.75, 1.0]
                );
                b_frame1 = px.to_vec();
                Ok(())
            },
        )
        .unwrap();

    // 5. Public-only A tries to use B's restricted binding -> rejected without scene change.
    assert_eq!(
        set_node(
            &mut sess_a1,
            5,
            COLOUR,
            ColourParams {
                binding: bind_b1.key,
                gain: 0.5,
            },
        ),
        Err("unavailable")
    );
    assert_eq!(
        sess_a1.commit_for(
            &owner_a,
            1,
            1,
            |_, _, _| panic!("unauthorized op must not render"),
            |_, _, _, _| panic!("unauthorized op must not publish"),
        ),
        Err("unavailable")
    );
    assert_eq!(sess_a1.version, 1);

    // 6. Exhaust A's device budget while B is live -> A refused, B continues cleanly.
    assert!(matches!(
        ctx_a1.allocate_extra(50_000),
        Err(IsolationError::BudgetExceeded {
            scope: BudgetScope::Owner,
            ..
        })
    ));

    // 7. A hits pending-fence DeviceLost while B has a live submission; B finishes cleanly.
    let (tris_a, view_a) = (
        vec![TraceTriangle {
            vertices: [[0., -1., 0.], [1., -1., 0.], [1., 1., 0.]],
            albedo: [0.5, 0.25, 0.75],
        }],
        TraceView {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
            environment: [0.75, 0.5, 0.25],
        },
    );
    let (tris_b, view_b) = (
        vec![TraceTriangle {
            vertices: [[0., -1., 0.], [1., -1., 0.], [1., 1., 0.]],
            albedo: [0.5, 0.25, 0.75],
        }],
        TraceView {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
            environment: [0.25, 0.75, 0.5],
        },
    );
    let sub_a_lost = ctx_a1
        .submit_with_gain(&tris_a, &view_a, 0.5, SimulatedFenceOutcome::DeviceLost)
        .unwrap();
    let sub_b_ok = ctx_b1
        .submit_with_gain(&tris_b, &view_b, 0.75, SimulatedFenceOutcome::Signaled)
        .unwrap();
    assert_eq!(
        sub_a_lost.wait_and_readback(),
        Err(IsolationError::DeviceLost(ctx_a1.context_id()))
    );
    assert_eq!(ledger.owner_snapshot(&owner_a).charged_bytes, 0);
    assert_eq!(sub_b_ok.wait_and_readback().unwrap(), b_frame1);

    // 8. A restarts on generation 2: old generation-1 binding rejected without scene mutation,
    //    new generation-2 context and binding succeed cleanly.
    let mut ops_a2 = OperationTable::new(owner_a, 2).unwrap();
    ops_a2.register(pub_op.clone()).unwrap();
    let bind_a2 = ops_a2.negotiate(&pub_op.negotiate_request()).unwrap();
    assert_ne!(bind_a2.key, bind_a1.key);

    let mut ctx_a2 = SimulatedPhysicalContext::new(
        WIDTH as u32,
        HEIGHT as u32,
        true,
        SimulatedColourMode::Swizzle,
        owner_a,
        2,
        200_000,
        32,
        Arc::clone(&ledger),
    )
    .unwrap();
    assert_ne!(ctx_a2.context_id().context_serial, ctx_a1.context_id().context_serial);
    assert_ne!(ctx_a2.context_id().context_serial, ctx_b1.context_id().context_serial);

    let mut sess_a2 = Session::new_for_connection(4096, owner_a, 2).unwrap();
    assert_eq!(sess_a2.bind_operation(bind_a1.clone()), Err("unavailable"));
    sess_a2.bind_operation(bind_a2.clone()).unwrap();
    seed_scene(&mut sess_a2, [0.75, 0.5, 0.25], [0.5, 0.25, 0.75]);
    assert_eq!(
        set_node(
            &mut sess_a2,
            5,
            COLOUR,
            ColourParams {
                binding: bind_a1.key,
                gain: 0.5,
            },
        ),
        Err("unavailable")
    );
    assert_eq!(
        sess_a2.commit_for(
            &owner_a,
            2,
            0,
            |_, _, _| panic!("stale generation-1 binding must not render"),
            |_, _, _, _| panic!("stale generation-1 binding must not publish"),
        ),
        Err("unavailable")
    );
    assert_eq!(sess_a2.version, 0);
    assert_eq!(sess_a2.used(), 0);

    // Fresh generation-2 scene and binding succeed cleanly while B stays intact.
    seed_scene(&mut sess_a2, [0.75, 0.5, 0.25], [0.5, 0.25, 0.75]);
    set_node(
        &mut sess_a2,
        5,
        COLOUR,
        ColourParams {
            binding: bind_a2.key,
            gain: 0.5,
        },
    )
    .unwrap();
    sess_a2
        .commit_for(
            &owner_a,
            2,
            0,
            |snap, gain, _| {
                let (tris, view) = snapshot_to_trace(snap);
                ctx_a2
                    .submit_with_gain(&tris, &view, gain, SimulatedFenceOutcome::Signaled)
                    .map_err(|_| "device")?
                    .wait_and_readback()
                    .map_err(|_| "device")
            },
            |v, _, _, _| {
                assert_eq!(v, 1);
                Ok(())
            },
        )
        .unwrap();

    // 9. A gen-2 pending-fence Timeout quarantines ONLY A gen 2; sibling B still completes frame 2.
    let sub_a2_timeout = ctx_a2
        .submit_with_gain(&tris_a, &view_a, 0.5, SimulatedFenceOutcome::Timeout)
        .unwrap();
    assert_eq!(
        sub_a2_timeout.wait_and_readback(),
        Err(IsolationError::QuarantinedGeneration {
            owner_token: owner_a,
            generation: 2,
        })
    );
    assert!(ledger.is_generation_quarantined(&owner_a, 2));
    assert!(!ledger.is_generation_quarantined(&owner_b, 1));
    sess_b1
        .commit_for(
            &owner_b,
            1,
            1,
            |snap, gain, _| {
                let (tris, view) = snapshot_to_trace(snap);
                ctx_b1
                    .submit_with_gain(&tris, &view, gain, SimulatedFenceOutcome::Signaled)
                    .map_err(|_| "device")?
                    .wait_and_readback()
                    .map_err(|_| "device")
            },
            |v, _, _, px| {
                assert_eq!(v, 2);
                assert_eq!(px, b_frame1.as_slice());
                Ok(())
            },
        )
        .unwrap();
}
