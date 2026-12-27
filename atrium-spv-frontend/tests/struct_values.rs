//! Struct values: returned from a function, and copied whole. What the
//! shaders compute is checked in atrium-spv-differential/tests/struct_values.rs.

#[path = "common/struct_shaders.rs"]
mod struct_shaders;

use atrium_spv_frontend::translate;
use atrium_spv_ir::{Op, Type};
use struct_shaders::{copies_nested_struct, returns_struct};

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
