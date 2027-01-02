//! Names.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

extern crate std;

use crate::name::{Name, Not, MOST};
use std::string::String;
use std::vec::Vec;

fn of(text: &str) -> Result<Vec<u8>, Not> {
    Name::of(text.as_bytes()).map(|name| name.bytes().to_vec())
}

#[test]
fn a_name_is_as_a_message_has_it() {
    let is = of("Www.Example.COM").unwrap();
    assert_eq!(is, b"\x03www\x07example\x03com\x00");
    assert_eq!(of("www.example.com."), Ok(is));
    assert_eq!(of("_a-1.x2").unwrap(), b"\x04_a-1\x02x2\x00");
    assert_eq!(Name::ROOT.bytes(), b"\x00");
}

#[test]
fn what_is_no_name_is_not_asked_for() {
    let long = "a".repeat(63);
    let many = [&long[..]; 3].join(".");
    for no in [
        "",
        ".",
        "..",
        "a..b",
        ".a.b",
        "a.b..",
        "one",
        "a b.c",
        "a.b\0",
        "a\\.b.c",
        "ä.example",
        "a/b.c",
        "a:53.b",
        "10.0.0.1",
        "1.2",
        "a.0x7f",
        "a.0X",
        &std::format!("{long}a.com"),
        &std::format!("{many}.{}.com", "b".repeat(58)),
    ] {
        assert_eq!(of(no), Err(Not::Name), "{no:?}");
    }
    for ours in [
        "localhost",
        "a.LocalHost.",
        "printer.local",
        "a.b.onion",
        "x.invalid",
        "y.test",
    ] {
        assert_eq!(of(ours), Err(Not::Ours), "{ours}");
    }
    for yes in [
        "a.0xg",
        "a.1b",
        "local.a",
        "a.notlocal",
        "1.0.0.10.in-addr.arpa",
    ] {
        assert!(of(yes).is_ok(), "{yes}");
    }
    assert_eq!(of(&std::format!("{long}.com")).unwrap().len(), 64 + 4 + 1);
    // With the lengths and the end it is 255 bytes: as long as can be.
    let most = std::format!("{many}.{}.com", "b".repeat(57));
    let most: String = most;
    assert_eq!((most.len(), of(&most).unwrap().len()), (253, MOST));
}

#[test]
fn who_is_below_whom() {
    let name = |text: &str| Name::of(text.as_bytes()).unwrap();
    let a = name("a.example.com");
    for above in ["a.example.com", "example.com"] {
        assert!(a.is_below(&name(above)), "{above}");
    }
    assert!(a.is_below(&Name::ROOT));
    for not in ["b.example.com", "ple.com", "b.a.example.com", "example.org"] {
        assert!(!a.is_below(&name(not)), "{not}");
    }
    // The bytes of one part may look like several.
    let mut odd = Name::ROOT;
    odd.push(b"x\x07example\x03com").unwrap();
    assert!(!odd.is_below(&name("example.com")));

    for home in ["router.home.arpa", "home.arpa", "nas.Internal"] {
        assert!(name(home).is_at_home(), "{home}");
    }
    for not in ["home.arpa.com", "xhome.arpa", "x.arpa", "a.xinternal"] {
        assert!(!name(not).is_at_home(), "{not}");
    }
}
