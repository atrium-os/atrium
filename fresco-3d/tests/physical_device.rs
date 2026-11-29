#![cfg(feature = "vulkan-extension")]
use fresco_bundle::physical::PhysicalBundle;
use fresco_vulkan::{
    physical::{TraceTriangle, TraceView},
    PhysicalRenderer,
};
use std::{fs, path::PathBuf};

fn check_sky(image: &[[f32; 4]], count: usize, gain: f32) {
    assert_eq!(image.len(), count);
    for p in image {
        for (actual, want) in p.iter().zip([gain * 0.25, gain * 0.5, gain * 0.75, 1.]) {
            assert!((actual - want).abs() < 1e-5, "pixel {p:?}");
        }
    }
}

#[test]
#[ignore = "requires a real Vulkan compute device and the public two-pass package"]
fn retire_pending_worker_and_enforce_exact_allocation() {
    let path = PathBuf::from(std::env::var_os("FRESCO_TEST_PUBLIC").unwrap());
    let bytes = fs::read(&path).unwrap();
    let bundle = PhysicalBundle::read(
        bytes.as_slice(),
        aqueduct::cas::hash(&bytes),
        aqueduct::cas::hash,
    )
    .unwrap();
    let view = TraceView {
        origin: [0., 0., 1.],
        lower_left: [-1., -1., 0.],
        horizontal: [2., 0., 0.],
        vertical: [0., 2., 0.],
        environment: [0.75, 0.5, 0.25],
    };
    let lease = || fs::File::open(&path).unwrap();
    let mut b = PhysicalRenderer::new(80, 60, &bundle, lease(), 200000).unwrap();
    let charged = b.allocation_bytes();
    let short = PhysicalRenderer::new(80, 60, &bundle, lease(), charged - 1)
        .err()
        .unwrap();
    assert!(
        short.to_string().contains("allocation exceeds owner grant"),
        "{short}"
    );
    let exact = PhysicalRenderer::new(80, 60, &bundle, lease(), charged).unwrap();
    assert_eq!(charged, exact.allocation_bytes());
    drop(exact);
    let before = b.trace_with_gain(&[], &view, 0.75).unwrap();
    check_sky(&before, 80 * 60, 0.75);

    let mut a = PhysicalRenderer::new(256, 256, &bundle, lease(), 4 << 20).unwrap();
    let offscreen = TraceTriangle {
        vertices: [[5., 5., 0.], [6., 5., 0.], [5., 6., 0.]],
        albedo: [1., 1., 1.],
    };
    let pending = a.submit_with_gain(&[offscreen; 5], &view, 0.25).unwrap();
    assert!(
        !pending.is_complete().unwrap(),
        "device already finished, no in-flight retirement observed"
    );
    // End A's generation after observing the submitted, unsignalled fence.
    // Its destructor drains that queue before freeing the storage.
    drop(pending);
    let sibling = b.submit_with_gain(&[], &view, 0.75).unwrap();
    drop(a);
    let after = sibling.readback().unwrap();
    assert_eq!(before, after);
    check_sky(&after, 80 * 60, 0.75);
    let mut next = PhysicalRenderer::new(80, 60, &bundle, lease(), charged).unwrap();
    check_sky(
        &next.trace_with_gain(&[], &view, 0.5).unwrap(),
        80 * 60,
        0.5,
    );
    eprintln!("{} family={} exact_allocation={} undersized_refused=1 pending_fence_observed=1 sibling_pixels=4800 replacement_pixels=4800",b.device_name,b.queue_family,charged);
}
