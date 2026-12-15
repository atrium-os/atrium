//! Aura's regulatory database (docs/spec/wifi.md §3.6, decision 9).
//!
//! wireless-regdb's `db.txt` (ISC licence, `data/`) is compiled into
//! [`COUNTRIES`] at build time, so the table is part of the signed system
//! image rather than a file read at run time. aura-mlme picks a country's
//! rules and sends them to the kernel (`SetRegulatory`), which enforces
//! them; an AP's Country element can only narrow them ([`intersect`]).

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
pub use aura_proto::RegRule;
use aura_proto::{reg_flags, MAX_REG_RULES};

pub struct Country {
    pub alpha2: [u8; 2],
    pub rules: &'static [RegRule],
}

include!(concat!(env!("OUT_DIR"), "/db.rs"));

/// The world rules ("00"), used until a country is known.
pub fn world() -> &'static Country {
    country(*b"00").expect("regdb has 00")
}

/// Zero-allocation country lookup in an arbitrary table slice.
pub(crate) fn country_in<'a>(table: &'a [Country], alpha2: [u8; 2]) -> Option<&'a Country> {
    let mut i = 0;
    while i < table.len() {
        if table[i].alpha2 == alpha2 {
            return Some(&table[i]);
        }
        i += 1;
    }
    None
}

/// A country's rules, by ISO 3166 alpha-2 code (upper case).
pub fn country(alpha2: [u8; 2]) -> Option<&'static Country> {
    country_in(COUNTRIES, alpha2)
}

/// Tighten-only intersection of a single rule pair.
pub(crate) fn intersect_rule(x: &RegRule, y: &RegRule) -> Option<RegRule> {
    let start = x.start_khz.max(y.start_khz);
    let end = x.end_khz.min(y.end_khz);
    if end <= start {
        return None;
    }
    Some(RegRule {
        start_khz: start,
        end_khz: end,
        max_bw_khz: x.max_bw_khz.min(y.max_bw_khz).min(end - start),
        max_eirp_mbm: x.max_eirp_mbm.min(y.max_eirp_mbm),
        flags: (x.flags | y.flags) & reg_flags::ALL,
    })
}

/// The rules allowed by both `a` and `b`: overlapping ranges only, the
/// smaller bandwidth and power, the union of the restrictions. The result
/// never allows anything `a` does not (tighten only).
pub fn intersect(a: &[RegRule], b: &[RegRule]) -> Vec<RegRule> {
    let mut out = Vec::new();
    for x in a {
        for y in b {
            if out.len() == MAX_REG_RULES {
                continue;
            }
            if let Some(rule) = intersect_rule(x, y) {
                out.push(rule);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        assert!(COUNTRIES.len() > 150);
        let w = world();
        // 2.4 GHz channels 1-11 usable everywhere; 5 GHz passive.
        let r = w.rules.iter().find(|r| r.start_khz == 2_402_000).unwrap();
        assert_eq!(r.flags, 0);
        assert!(w.rules.iter().filter(|r| r.start_khz >= 5_000_000).all(|r| r.flags & reg_flags::NO_IR != 0));
        let de = country(*b"DE").unwrap();
        assert!(de.rules.len() <= MAX_REG_RULES);
        // 100 mW = 20 dBm.
        assert!(de.rules.iter().any(|r| r.start_khz == 2_400_000 && r.max_eirp_mbm == 2000));
        assert!(de.rules.iter().any(|r| r.flags & reg_flags::DFS != 0));
        for c in COUNTRIES {
            assert!(c.rules.len() <= MAX_REG_RULES, "{:?}", c.alpha2);
            assert!(c.rules.iter().all(|r| r.start_khz < r.end_khz
                && r.max_bw_khz > 0
                && r.max_bw_khz <= r.end_khz - r.start_khz
                && (0..=3600).contains(&r.max_eirp_mbm)));
        }
        assert!(country(*b"ZZ").is_none());
    }

    #[test]
    fn intersection_only_tightens() {
        let us = country(*b"US").unwrap().rules;
        let jp = country(*b"JP").unwrap().rules;
        let w = world().rules;
        for (a, b) in [(us, jp), (w, us), (jp, w)] {
            for r in intersect(a, b) {
                // Every resulting rule lies inside some rule of `a` with no
                // more power or bandwidth and at least its restrictions.
                assert!(a.iter().any(|x| x.start_khz <= r.start_khz
                    && r.end_khz <= x.end_khz
                    && r.max_eirp_mbm <= x.max_eirp_mbm
                    && r.max_bw_khz <= x.max_bw_khz
                    && r.flags & x.flags == x.flags));
            }
        }
        // Channel 13 (2472 MHz): allowed in JP, not in the US.
        let ok = |rules: &[RegRule], mhz: u32| rules.iter().any(|r| r.start_khz <= mhz * 1000 - 10_000 && mhz * 1000 + 10_000 <= r.end_khz);
        assert!(ok(jp, 2472) && !ok(us, 2472));
        assert!(!ok(&intersect(jp, us), 2472));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_intersect_rule_symmetric_and_tightening() {
        let x = RegRule {
            start_khz: kani::any(),
            end_khz: kani::any(),
            max_bw_khz: kani::any(),
            max_eirp_mbm: kani::any(),
            flags: kani::any(),
        };
        let y = RegRule {
            start_khz: kani::any(),
            end_khz: kani::any(),
            max_bw_khz: kani::any(),
            max_eirp_mbm: kani::any(),
            flags: kani::any(),
        };
        let xy = intersect_rule(&x, &y);
        let yx = intersect_rule(&y, &x);
        assert_eq!(xy, yx);
        if let Some(r) = xy {
            assert!(r.start_khz < r.end_khz);
            assert!(r.start_khz >= x.start_khz && r.start_khz >= y.start_khz);
            assert!(r.end_khz <= x.end_khz && r.end_khz <= y.end_khz);
            assert!(r.max_bw_khz <= x.max_bw_khz && r.max_bw_khz <= y.max_bw_khz);
            assert!(r.max_bw_khz <= r.end_khz - r.start_khz);
            assert!(r.max_eirp_mbm <= x.max_eirp_mbm && r.max_eirp_mbm <= y.max_eirp_mbm);
            assert_eq!(r.flags & (x.flags & reg_flags::ALL), x.flags & reg_flags::ALL);
            assert_eq!(r.flags & (y.flags & reg_flags::ALL), y.flags & reg_flags::ALL);
            assert_eq!(r.flags & !reg_flags::ALL, 0);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_country_lookup_bounds() {
        static R: [RegRule; 1] = [RegRule {
            start_khz: 2_402_000,
            end_khz: 2_472_000,
            max_bw_khz: 20_000,
            max_eirp_mbm: 2000,
            flags: 0,
        }];
        let tbl = [
            Country { alpha2: *b"00", rules: &R },
            Country { alpha2: *b"US", rules: &R },
            Country { alpha2: *b"DE", rules: &R },
        ];
        let code: [u8; 2] = kani::any();
        match country_in(&tbl, code) {
            Some(c) => {
                assert_eq!(c.alpha2, code);
                assert!(!c.rules.is_empty());
            }
            None => {
                assert!(code != *b"00" && code != *b"US" && code != *b"DE");
            }
        }
    }
}
