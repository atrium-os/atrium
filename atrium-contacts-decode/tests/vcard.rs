use atrium_message::Message;
use album::card::Card;
use atrium_contacts_decode::decode::{read, Decoder};
use atrium_contacts_decode::{write, Answer, Ask};

const APPLE: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:-//Apple Inc.//iPhone OS 17.0//EN\r\nN:Lovelace;Ada;Augusta;;\r\nFN:Ada Lovelace\r\nORG:Analytical Engines;Research;\r\nitem1.EMAIL;type=INTERNET;type=pref:ada@example.org\r\nitem1.X-ABLabel:_$!<Other>!$_\r\nTEL;type=CELL;type=VOICE;type=pref:+44 20 7946 0000\r\nitem2.ADR;type=HOME;type=pref:;;12 St James's\\nSquare;London;;SW1Y 4JH;United Kingdom\r\nBDAY;X-APPLE-OMIT-YEAR=1604:1604-12-10\r\nNOTE:Wrote the first\\, program.\\nTwo lines\r\nCATEGORIES:Friends,Math\r\nX-SOCIALPROFILE;type=twitter:x-apple:ada\r\nPHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ\r\nEND:VCARD\r\n";

const OLD: &str = "BEGIN:VCARD\nVERSION:2.1\nN;CHARSET=ISO-8859-1;ENCODING=QUOTED-PRINTABLE:M=FCller;J=FCrgen;;Dr.;Jr.\nX-OLD;CHARSET=ISO-8859-1;ENCODING=QUOTED-PRINTABLE:a=FC,b=0D=0Ac\nTEL;HOME;VOICE:030 1234567\nNOTE;ENCODING=QUOTED-PRINTABLE:line one=0D=0Aline=\n two\nEND:VCARD\n";

#[test]
fn an_apple_card_reads_with_its_labels_and_its_yearless_birthday() {
    let r = read(APPLE);
    assert_eq!(r.cards.len(), 1);
    let c = &r.cards[0];
    assert_eq!((c.given.as_str(), c.family.as_str(), c.display.as_str()), ("Ada Augusta", "Lovelace", "Ada Lovelace"));
    assert_eq!(c.org, "Analytical Engines, Research");
    assert_eq!((c.emails[0].label.as_str(), c.emails[0].value.as_str()), ("other", "ada@example.org"));
    assert_eq!((c.phones[0].label.as_str(), c.phones[0].value.as_str()), ("mobile", "+44 20 7946 0000"));
    assert_eq!(c.addresses[0].street, "12 St James's\nSquare");
    assert_eq!((c.addresses[0].city.as_str(), c.addresses[0].label.as_str()), ("London", "home"));
    let b = c.birthday.unwrap();
    assert_eq!((b.year, b.month, b.day), (None, 12, 10));
    assert_eq!(c.note, "Wrote the first, program.\nTwo lines");
    assert_eq!(c.groups, ["Friends", "Math"]);
    assert_eq!(c.extra.len(), 1, "the social profile is kept, PRODID isn't");
    assert_eq!(c.extra[0].name, "X-SOCIALPROFILE");
    assert_eq!(r.left_out.get("photos, logos, sounds and keys (not kept yet)"), Some(&1));
}

#[test]
fn an_old_card_in_quoted_printable_latin1_reads() {
    let r = read(OLD);
    let c = &r.cards[0];
    assert_eq!((c.family.as_str(), c.given.as_str()), ("Müller", "Jürgen"));
    assert_eq!((c.phones[0].label.as_str(), c.phones[0].value.as_str()), ("home", "030 1234567"));
    assert_eq!(c.note, "line one\nline two");
    assert_eq!((c.prefix.as_str(), c.suffix.as_str()), ("Dr.", "Jr."), "honorifics kept (C1-L3)");
    let x = &c.extra[0];
    assert_eq!((x.name.as_str(), x.value.as_str()), ("X-OLD", "aü\\,b\\nc"), "stored as 4.0 text (C1-L1)");
    assert!(x.params.is_empty(), "no ENCODING or CHARSET kept");
    let back = read(&write::cards([c])).cards.remove(0);
    assert_eq!((back.prefix.as_str(), back.suffix.as_str(), back.extra[0].value.as_str()), ("Dr.", "Jr.", "aü\\,b\\nc"));
}

#[test]
fn what_is_written_reads_back_the_same() {
    let mut c = read(APPLE).cards.remove(0);
    c.id = 0x1234_5678_9abc_def0_1122_3344_5566_7788;
    c.note = "semi; colon, comma \\ back\nslash".into();
    c.title = "é".repeat(100);
    let s = write::cards([&c]);
    let mut back = read(&s).cards.remove(0);
    assert_eq!(back.extra.iter().filter(|x| x.name == "UID").count(), 1, "the id goes out as UID");
    back.extra.retain(|x| x.name != "UID");
    back.id = c.id;
    assert_eq!(back, c);
}

#[test]
fn hostile_files_are_bounded_and_cannot_smuggle_lines() {
    // A value can't end the card or add a property once read and written.
    let evil = "BEGIN:VCARD\r\nFN:Eve\r\nX-EVIL:a\\nEND:VCARD\\nBEGIN:VCARD\\nFN:Mallory\r\nNOTE:x\u{1b}[2Jy\u{2028}z\r\nEND:VCARD\r\n";
    let r = read(evil);
    assert_eq!(r.cards.len(), 1);
    assert_eq!(r.cards[0].note, "x[2Jy\nz", "the escape character gone, the line separator a newline");
    let again = read(&write::cards(&r.cards));
    assert_eq!(again.cards.len(), 1, "the kept value stays one inert property");
    // No name at all, nested cards, a card cut off.
    let r = read("BEGIN:VCARD\nNOTE:nameless\nEND:VCARD\nBEGIN:VCARD\nFN:Outer\nAGENT:\nBEGIN:VCARD\nFN:Inner\nEND:VCARD\nEND:VCARD\nBEGIN:VCARD\nFN:Cut");
    assert_eq!(r.cards.iter().map(Card::name).collect::<Vec<_>>(), ["Outer"]);
    assert_eq!(r.left_out.len(), 3, "{:?}", r.left_out);
    // A long folded line is refused without being kept whole.
    let long = format!("BEGIN:VCARD\nFN:A\nX-BIG:{}\nEND:VCARD\n", "x\n ".repeat(300_000));
    let r = read(&long);
    assert_eq!(r.cards.len(), 1);
    assert!(r.cards[0].extra.is_empty());
    assert_eq!(r.left_out.get("a line too long"), Some(&1));
    // Many values: 32 kept.
    let many = format!("BEGIN:VCARD\nFN:A\n{}END:VCARD\n", "EMAIL:a@b.c\n".repeat(100));
    let r = read(&many);
    assert_eq!(r.cards[0].emails.len(), 32);
}

#[test]
fn the_session_pages_cards_and_says_what_it_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.vcf");
    let one = |i: usize| format!("BEGIN:VCARD\nFN:Person {i}\nNOTE:{}\nEND:VCARD\n", "n".repeat(10_000));
    std::fs::write(&p, (0..1000).map(one).collect::<String>() + "BEGIN:VCARD\nNOTE:x\nEND:VCARD\n").unwrap();
    let mut d = Decoder::default();
    let Answer::Opened { cards, notes } = d.call(Ask::Open, Some(std::fs::File::open(&p).unwrap())).unwrap() else { panic!() };
    assert_eq!(cards, 1000);
    assert_eq!(notes.len(), 1);
    assert!(d.call(Ask::Open, Some(std::fs::File::open(&p).unwrap())).is_err());
    let mut from = 0;
    let mut got = 0;
    let mut pages = 0;
    loop {
        let Answer::Page { cards, next } = d.call(Ask::Page { from }, None).unwrap() else { panic!() };
        assert!(cards.len() <= atrium_contacts_decode::PAGE_BYTES);
        let v: Vec<Card> = serde_json::from_slice(&cards).unwrap();
        got += v.len();
        pages += 1;
        match next {
            Some(n) => from = n,
            None => break,
        }
    }
    assert_eq!(got, 1000);
    assert!(pages > 1, "10 MB of cards come in more than one page");
    assert!(d.call(Ask::Page { from: 1001 }, None).is_err());
    let frame = Answer::Page { cards: vec![b'x'; atrium_contacts_decode::PAGE_BYTES], next: None }.to_frame();
    assert!(Answer::from_frame(&frame, atrium_contacts_decode::MAX_ANSWER).is_ok());
}

#[test]
fn a_long_quoted_printable_line_is_read_in_linear_time() {
    // C1-L4: a big head naming QUOTED-PRINTABLE, then soft breaks only.
    let head = format!("X-{}", "A".repeat(100_000));
    let evil = format!("BEGIN:VCARD\nFN:A\n{head};ENCODING=QUOTED-PRINTABLE:={}\nEND:VCARD\n", "\n=".repeat(200_000));
    let t = std::time::Instant::now();
    let r = read(&evil);
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "took {:?}", t.elapsed());
    assert_eq!(r.cards.len(), 1, "{:?}", r.left_out);
    assert_eq!(r.left_out.get("a line too long"), Some(&1));
}
