//! Struct values, by what the shaders compute: Cranelift and the bespoke
//! x86-64 backend against the values the source gives.

#[path = "../../atrium-spv-frontend/tests/common/struct_shaders.rs"]
mod struct_shaders;

use atrium_spv_differential::{BespokeX86Runner, CraneliftRunner};
use atrium_spv_tests::harness::{BackendError, ShaderRunner};
use atrium_spv_tests::interpreter::ShaderInputs;
use struct_shaders::{copies_nested_struct, returns_struct};

fn gives(spirv: &[u8], want: [f32; 4], what: &str) {
    let inputs = ShaderInputs::default();
    let mut ran = 0;
    let runners: [&dyn ShaderRunner; 2] = [&CraneliftRunner, &BespokeX86Runner];
    for runner in runners {
        match runner.run(spirv, &inputs) {
            Ok(out) => {
                assert!(!out.pixels.is_empty(), "{what}: {}", runner.name());
                for p in &out.pixels {
                    assert_eq!(*p, want, "{what}: {}", runner.name());
                }
                ran += 1;
            }
            Err(BackendError::Unsupported(why)) => {
                assert_ne!(runner.name(), CraneliftRunner.name(), "{what}: {why}");
                println!("{what}: {} skipped: {why}", runner.name());
            }
            Err(e) => panic!("{what}: {}: {e:?}", runner.name()),
        }
    }
    assert!(ran > 0);
}

#[test]
fn a_returned_struct_has_the_value_of_the_return_taken() {
    gives(&returns_struct(0.2), [0.2, 0.2, 0.2, 0.25], "the first return");
    gives(&returns_struct(0.8), [0.5, 0.25, 0.125, 0.75], "the second, a constant");
}

#[test]
fn a_copied_nested_struct_keeps_its_members() {
    for pad in [0, 7, 20, 33, 64] {
        gives(&copies_nested_struct(pad), [0.5, 0.75, 0.5, 1.0], &format!("pad {pad}"));
    }
}
