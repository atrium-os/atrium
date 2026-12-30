//! What a badge says of whoever calls.
#![allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
use columen_rt::badge::{InstanceBadge, ALL_RIGHTS, ENTRY_BITS, LAST_NUMBER};

#[test]
fn a_badge_is_a_number_and_rights() {
    for number in [0, 1, 37, 1 << 24 << ENTRY_BITS | 31, LAST_NUMBER] {
        for rights in [0, 1, 2, 3, 1 << 19, ALL_RIGHTS] {
            let badge = InstanceBadge::new(number, rights).unwrap();
            assert_eq!(badge.number(), number);
            assert_eq!(u64::try_from(badge.entry()), Ok(number % 32));
            assert_eq!(InstanceBadge::from_raw(badge.raw()).raw(), badge.raw());
            let bare = InstanceBadge::new(number, 0).unwrap();
            let other = InstanceBadge::new(number ^ 32, rights).unwrap();
            assert!(badge.same_instance(bare) && !badge.same_instance(other));
            for bit in 0..20 {
                assert_eq!(badge.may(1 << bit), rights >> bit & 1 == 1);
            }
            assert!(badge.may(rights) && badge.may(0) && !badge.may(1 << 20));
            assert_eq!(badge.may(ALL_RIGHTS), rights == ALL_RIGHTS);
        }
    }
    assert!(InstanceBadge::new(LAST_NUMBER + 1, 0).is_none());
    assert!(InstanceBadge::new(1, ALL_RIGHTS + 1).is_none());
}
