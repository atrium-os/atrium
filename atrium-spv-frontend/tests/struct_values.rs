//! Struct values: returned from a function, and copied whole. What the
//! shaders compute is checked in atrium-spv-differential/tests/struct_values.rs.

#[path = "common/struct_shaders.rs"]
mod struct_shaders;

use atrium_spv_frontend::translate;
use atrium_spv_ir::{Op, Type};
use struct_shaders::{big_values, copies_nested_struct, doubling_struct, returns_struct, Use};

/// Two returns meet: one Phi for each member of the struct, before anything
/// else in their block.
#[test]
fn a_returned_struct_is_one_phi_a_member() {
    let m = translate(&returns_struct(0.2)).expect("a function that returns a struct");
    let f = &m.functions[0];
    let block = f.blocks.values().find(|b| b.insts.iter().any(|i| matches!(i.op, Op::Phi(_)))).expect("a block with Phis");
    let phis: Vec<_> = block.insts.iter().take_while(|i| matches!(i.op, Op::Phi(_))).collect();
    assert_eq!(phis.len(), 2);
    assert_eq!(block.insts.iter().filter(|i| matches!(i.op, Op::Phi(_))).count(), 2);
    for phi in &phis {
        let Op::Phi(arms) = &phi.op else { unreachable!() };
        assert_eq!(arms.len(), 2);
        assert_ne!(arms[0].from, arms[1].from);
    }
    assert_ne!(phis[0].result.as_ref().unwrap().ty, Type::F32, "the vec3 first");
    assert_eq!(phis[1].result.as_ref().unwrap().ty, Type::F32);
}

/// SPIR-V numbers its ids and the IR numbers its values: that a member's value
/// has the number of some struct's id says nothing. The numbers are moved
/// against each other over the whole range in which they can meet.
#[test]
fn struct_members_are_not_mistaken_for_other_structs() {
    let ops = |pad: u32| {
        let m = translate(&copies_nested_struct(pad)).unwrap_or_else(|e| panic!("pad {pad}: {e:?}"));
        let f = &m.functions[0];
        assert_eq!(f.blocks.len(), 1);
        f.blocks[&f.entry_block].insts.iter().map(|i| format!("{:?} {:?}", i.op, i.result)).collect::<Vec<_>>()
    };
    let first = ops(0);
    for pad in 1..128 {
        assert_eq!(ops(pad), first, "pad {pad}");
    }
}

/// The largest value taken apart has 1024 leaves, however they are nested.
/// Past it the module is refused before anything is emitted: three nested
/// arrays of about 1024 would be half a billion loads.
#[test]
fn a_value_of_too_many_leaves_is_refused() {
    for how in [Use::Store, Use::Load, Use::CopyMemory] {
        for within in [&[1024][..], &[32, 32], &[8, 8, 16]] {
            let got = translate(&big_values(within, how));
            assert!(got.is_ok(), "{how:?} {within:?}: {:?}", got.err());
        }
        for past in [&[1025][..], &[32, 33], &[1024, 1024, 511]] {
            let got = translate(&big_values(past, how)).map(|_| ());
            let why = got.expect_err("refused").to_string();
            assert!(why.contains("more than 1024 leaves"), "{how:?} {past:?}: {why}");
        }
        // 4 GiB each: the variable's own size is refused, before its value.
        assert!(translate(&big_values(&[1024, 1024, 1024], how)).is_err());
    }
}

/// A type is measured once, not once for each place that names it: 2^30 here.
#[test]
fn a_struct_that_doubles_at_every_level_is_refused_at_once() {
    let start = std::time::Instant::now();
    assert!(translate(&doubling_struct(30)).is_err());
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
}
