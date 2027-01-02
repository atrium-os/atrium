//! The client over a store that says what the test wants.

use crate::calls::{DONE, FAILED, LATER};
use crate::client::{Files, No, Tended, HERE};
use columen_abi::{MessageInfo, SlotAddr};
use columen_rt::buffer::{Buffer, WORDS};
use columen_rt::cap::{Cap, Kernel};
use columen_rt::start::Service;
use columen_rt::{Gate, Registers};
use std::cell::RefCell;
use std::sync::atomic::AtomicU64;

/// A store that says of each of its answers which it is, one after the
/// other.
struct Says {
    buffer: [AtomicU64; WORDS],
    answers: RefCell<Vec<(u16, [u64; 6])>>,
}

impl Gate for Says {
    fn enter(&self, r: &mut Registers) {
        let (label, words) = self.answers.borrow_mut().remove(0);
        r.trap = 0;
        r.capability = 0;
        r.info = MessageInfo::new(label, 6, 0).unwrap().raw();
        r.words = words;
    }
}

/// Who asks a store that hasn't looked through its volume yet asks again:
/// a change goes on by itself, and who tidies up hears that there is more
/// to do and not that something is wrong.
#[test]
fn later_is_no_fault() {
    let says = Says {
        buffer: std::array::from_fn(|_| 0.into()),
        answers: RefCell::default(),
    };
    let k = Kernel::new(&says).with(Buffer::over(&says.buffer));
    let files = Files(Service {
        way: Cap::at(SlotAddr::root(3)),
        patience: 9,
    });
    let answers = |all: &[(u16, u64)]| {
        assert!(says.answers.borrow().is_empty());
        let all = all.iter().map(|(label, n)| (*label, [1, *n, 50, 0, 0, 0]));
        says.answers.borrow_mut().extend(all);
    };
    answers(&[(LATER, 0), (DONE, 1), (DONE, 0), (FAILED, 0)]);
    let tended = |more, room| Ok(Tended { more, room });
    assert_eq!(files.tend(&k, 1), tended(true, None));
    assert_eq!(files.tend(&k, 1), tended(true, Some(50)));
    assert_eq!(files.tend(&k, 1), tended(false, Some(50)));
    assert_eq!(files.tend(&k, 1), Err(No::Failed));
    answers(&[(LATER, 0), (LATER, 0), (DONE, 7)]);
    assert!(files.draft(&k, None, || 1).is_ok());
    answers(&[(LATER, 0), (FAILED, 0)]);
    assert_eq!(files.remove(&k, (HERE, b"a"), 1, || 1), Err(No::Failed));
    assert!(says.answers.borrow().is_empty());
}
