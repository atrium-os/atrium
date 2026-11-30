//! Tables of contents, cross-references and tab stops through .docx and .odt.

use officina_convert::{docx, odt};
use officina_core::history::Op;
use officina_text::fields;
use officina_text::model::{Field, Leader, Para, TabAlign, TabStop, TextDoc, OBJECT_CHAR};
use officina_text::ops::TextOp;

/// Headings with body text, a TOC at the top, a page and a text reference to
/// chapter 2, and a paragraph with its own tab stops.
pub fn toc_doc() -> TextDoc {
    let mut d = TextDoc::new();
    d.blocks.remove(0);
    let h1 = d.styles.by_name("Heading 1").unwrap();
    let h2 = d.styles.by_name("Heading 2").unwrap();
    d.push_para("Report", 0, vec![]);
    for c in 1..=3 {
        d.push_para(&format!("Chapter {c}"), h1, vec![]);
        d.push_para(&format!("Section {c}.1"), h2, vec![]);
        d.push_para("Body text.", 0, vec![]);
    }
    let ops = fields::toc_ops(&mut d, 1, 3);
    for op in ops {
        op.apply(&mut d);
    }
    let target = d.blocks.iter().filter_map(|b| b.as_para()).find(|p| p.text == "Chapter 2" && p.props.toc.is_none()).unwrap().id;
    let mut a = d.attrs.get(0).clone();
    a.field = Some(Field::PageRef(target));
    let pa = d.attrs.intern(a.clone());
    a.field = Some(Field::TextRef(target));
    let ta = d.attrs.intern(a);
    let text = format!("See {OBJECT_CHAR} on page {OBJECT_CHAR}.");
    let mut p = Para::new(d.new_id(), &text, 0);
    p.runs = vec![(0, 0), (4, ta), (7, 0), (16, pa), (19, 0)];
    p.props.tabs = Some(vec![TabStop { pos: 2880, align: TabAlign::Center, leader: Leader::None }, TabStop { pos: 7200, align: TabAlign::Decimal, leader: Leader::Dashes }]);
    p.props.indent_start = Some(720);
    let n = d.blocks.len() as u32;
    TextOp::Insert { at: n, blocks: vec![officina_text::model::Block::Para(p)] }.apply(&mut d);
    d.field_values.insert(Field::PageRef(target), "2".into());
    d
}

/// What a reader must get back: TOC entries (level, text, target heading's
/// text) and the references' targets and values, the tab stops.
pub fn shape(d: &TextDoc) -> (Vec<(u8, String, String)>, Vec<(String, String)>, Option<Vec<TabStop>>) {
    let name = |id| d.index_of(id).and_then(|i| d.para(i)).map_or("?".to_string(), |p| p.text.clone());
    let mut toc = Vec::new();
    let mut refs = Vec::new();
    let mut tabs = None;
    for b in d.blocks.iter() {
        let p = b.as_para().unwrap();
        let f = d.fields_in(p);
        if let Some(l) = p.props.toc {
            let target = f.first().map_or("none".to_string(), |x| name(x.1.target()));
            toc.push((l, p.text.split('\t').next().unwrap().to_string(), target));
        } else {
            refs.extend(f.iter().map(|x| (format!("{:?}", std::mem::discriminant(&x.1)).len().to_string() + &name(x.1.target()), d.field_text(x.1))));
        }
        if p.text.starts_with("See ") {
            tabs = p.props.tabs.clone();
        }
    }
    (toc, refs, tabs)
}

#[test]
fn toc_and_references_round_trip() {
    let d = toc_doc();
    let want = shape(&d);
    assert_eq!(want.0.len(), 6);
    assert_eq!(want.1.len(), 2);
    for (fmt, bytes) in [("docx", docx::write(&d, Vec::new()).unwrap().to_vec()), ("odt", odt::write(&d, Vec::new()).unwrap().to_vec())] {
        let r = if fmt == "docx" { docx::read(&bytes).unwrap().0 } else { odt::read(&bytes).unwrap().0 };
        let got = shape(&r);
        assert_eq!(got.0, want.0, "{fmt} contents");
        assert_eq!(got.1, want.1, "{fmt} references");
        assert_eq!(got.2, want.2, "{fmt} tab stops");
        // Update finds it current.
        let mut r = r;
        assert!(fields::toc_ops(&mut r, 0, 3).is_empty(), "{fmt}: contents read back are current");
    }
}

#[test]
fn a_single_contents_entry_keeps_its_level_and_target_through_docx() {
    let mut d = TextDoc::new();
    let h2 = d.styles.by_name("Heading 2").unwrap();
    d.push_para("Only chapter", h2, vec![]);
    for op in fields::toc_ops(&mut d, 0, 2) {
        op.apply(&mut d);
    }
    let bytes = docx::write(&d, Vec::new()).unwrap();
    let (back, _) = docx::read(&bytes).unwrap();
    assert_eq!(shape(&back).0, vec![(2, "Only chapter".into(), "Only chapter".into())]);
}

#[cfg(test)]
fn read_document_xml(xml: &[u8]) -> TextDoc {
    let mut zip = officina_convert::zip::ZipWriter::new(Vec::new());
    zip.add("word/document.xml", xml).unwrap();
    docx::read(&zip.finish().unwrap()).unwrap().0
}

#[test]
fn an_empty_contents_message_keeps_its_default_style_through_odt() {
    // Word caches a localized message as ordinary formatted text in the TOC field.
    let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
        <w:p><w:pPr><w:spacing w:before="120"/></w:pPr>
            <w:r><w:fldChar w:fldCharType="begin"/><w:instrText> TOC </w:instrText><w:fldChar w:fldCharType="separate"/></w:r>
            <w:r><w:rPr><w:i/></w:rPr><w:t>Es wurden keine Einträge für das Inhaltsverzeichnis gefunden.</w:t></w:r>
            <w:r><w:fldChar w:fldCharType="end"/></w:r></w:p>
        <w:p><w:bookmarkStart w:id="1" w:name="chapter"/><w:r><w:t>Chapter</w:t></w:r><w:bookmarkEnd w:id="1"/></w:p>
        <w:p><w:pPr><w:spacing w:before="120"/></w:pPr>
            <w:r><w:fldChar w:fldCharType="begin"/><w:instrText> TOC </w:instrText><w:fldChar w:fldCharType="separate"/></w:r>
            <w:r><w:t>Chapter</w:t><w:tab/></w:r><w:fldSimple w:instr="PAGEREF chapter"><w:r><w:t>1</w:t></w:r></w:fldSimple>
            <w:r><w:fldChar w:fldCharType="end"/></w:r></w:p>
    </w:body></w:document>"#;
    let d = read_document_xml(xml.as_bytes());
    let bytes = odt::write(&d, Vec::new()).unwrap();
    let (back, _) = odt::read(&bytes).unwrap();
    for doc in [&d, &back] {
        let message = doc.para(0).unwrap();
        assert_eq!(message.text, "Es wurden keine Einträge für das Inhaltsverzeichnis gefunden.");
        assert_eq!(message.props.toc, Some(1));
        assert!(doc.fields_in(message).is_empty());
        assert_eq!(message.style, 0);
        assert_eq!(message.props.space_before, Some(120));
        assert_eq!(doc.attrs.get(message.attr_at(0)).italic, Some(true));
        let linked = doc.para(2).unwrap();
        assert_eq!(linked.props.toc, Some(1));
        assert_eq!(doc.fields_in(linked)[0].1, Field::PageRef(doc.para(1).unwrap().id));
    }
    let entry = back.para(2).unwrap();
    assert_eq!(back.styles.styles[entry.style as usize].name.as_ref(), "Contents 1");
}

#[test]
fn field_delimiters_alone_do_not_make_body_paragraphs_contents_entries() {
    let xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
        <w:p><w:r><w:t>Contents</w:t><w:fldChar w:fldCharType="begin"/>
            <w:instrText> TOC </w:instrText><w:fldChar w:fldCharType="separate"/></w:r></w:p>
        <w:p><w:r><w:t>First chapter</w:t></w:r></w:p>
        <w:p><w:r><w:fldChar w:fldCharType="end"/><w:br w:type="page"/><w:t>Body text</w:t></w:r></w:p>
    </w:body></w:document>"#;
    let d = read_document_xml(xml);
    let paras: Vec<_> = d.blocks.iter().filter_map(|b| b.as_para()).map(|p| (p.text.as_str(), p.props.toc)).collect();
    assert_eq!(paras, [("Contents", None), ("First chapter", Some(1)), ("\u{000c}Body text", None)]);
}

#[test]
fn a_missing_page_reference_with_no_cached_text_leaves_no_contents_entry() {
    let xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
        <w:p><w:r><w:fldChar w:fldCharType="begin"/><w:instrText> TOC </w:instrText>
            <w:fldChar w:fldCharType="separate"/></w:r>
            <w:r><w:rPr><w:b/></w:rPr><w:fldChar w:fldCharType="begin"/>
            <w:instrText> PAGEREF missing </w:instrText><w:fldChar w:fldCharType="end"/></w:r>
            <w:r><w:fldChar w:fldCharType="end"/></w:r></w:p>
    </w:body></w:document>"#;
    let d = read_document_xml(xml);
    let p = d.para(0).unwrap();
    assert!(p.text.is_empty());
    assert_eq!(p.props.toc, None);
    let typing = d.attrs.get(p.attr_at(0));
    assert_eq!(typing.field, None);
    assert_eq!(typing.bold, Some(true));
}

#[test]
fn toc_levels_and_styles_round_trip_through_native_docx_and_odt() {
    use officina_text::model::{TocOptions, TocStyle};
    use officina_text::native;

    for opts in [
        TocOptions { max_level: 2, style: TocStyle::Modern, leader: Leader::Dashes, show_page_numbers: true },
        TocOptions { max_level: 4, style: TocStyle::Formal, leader: Leader::None, show_page_numbers: false },
        TocOptions { max_level: 1, style: TocStyle::Simple, leader: Leader::Line, show_page_numbers: true },
        TocOptions { max_level: 3, style: TocStyle::Modern, leader: Leader::None, show_page_numbers: true },
    ] {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let h1 = d.styles.by_name("Heading 1").unwrap();
        let h2 = d.styles.by_name("Heading 2").unwrap();
        let h3 = d.styles.by_name("Heading 3").unwrap();
        d.push_para("Chapter One", h1, vec![]);
        d.push_para("Section One", h2, vec![]);
        d.push_para("Detail One", h3, vec![]);
        d.settings.toc = opts;
        for op in fields::toc_ops_with(&mut d, 0, opts) {
            op.apply(&mut d);
        }
        let want_range = fields::toc_range(&d, None).unwrap();

        let nat = native::load(&native::save_to_vec(&d, &[])).unwrap().doc;
        let dx = docx::read(&docx::write(&d, Vec::new()).unwrap()).unwrap().0;
        let od = odt::read(&odt::write(&d, Vec::new()).unwrap()).unwrap().0;

        assert_eq!(nat.settings.toc, opts, "native: {opts:?}");
        for (label, mut back) in [("native", nat), ("docx", dx), ("odt", od)] {
            assert_eq!(back.settings.toc.max_level, opts.max_level, "{label}: depth {opts:?}");
            assert_eq!(back.settings.toc.style, opts.style, "{label}: style {opts:?}");
            assert_eq!(back.settings.toc.show_page_numbers, opts.show_page_numbers, "{label}: pages {opts:?}");
            if opts.show_page_numbers {
                assert_eq!(back.settings.toc.leader, opts.leader, "{label}: leader {opts:?}");
            }
            assert_eq!(fields::toc_range(&back, None), Some(want_range), "{label}: range {opts:?}");
            let first = back.para(0).unwrap();
            let target = back.toc_target(first).expect("TOC target resolves");
            assert_eq!(back.para(back.index_of(target).unwrap()).unwrap().text, "Chapter One", "{label}");
            assert!(fields::toc_ops_with(&mut back, 0, opts).is_empty(), "{label}: current after round trip {opts:?}");
        }
    }
}

#[test]
fn bookmarks_and_hyperlinks_round_trip_through_native_docx_and_odt() {
    use officina_text::model::{Bookmark, CharAttrs, LINK_COLOR};
    use officina_text::native;

    let mut d = TextDoc::new();
    d.blocks.remove(0);
    let ext = d.attrs.intern(CharAttrs { link: Some("https://example.org/docs?a=1&b=2".into()), color: Some(LINK_COLOR), underline: Some(true), ..Default::default() });
    let mail = d.attrs.intern(CharAttrs { link: Some("mailto:team@example.org".into()), color: Some(LINK_COLOR), underline: Some(true), ..Default::default() });
    let int = d.attrs.intern(CharAttrs { link: Some("#target_mid".into()), color: Some(LINK_COLOR), underline: Some(true), ..Default::default() });
    let b0 = d.push_para("Visit site or email or jump.", 0, vec![(0, 0), (6, ext), (10, 0), (14, mail), (19, 0), (23, int), (27, 0)]);
    let b1 = d.push_para("Hello bookmarked world!", 0, vec![]);
    let b2 = d.push_para("", 0, vec![]);
    let id0 = d.para(b0).unwrap().id;
    let id1 = d.para(b1).unwrap().id;
    let id2 = d.para(b2).unwrap().id;
    d.bookmarks.insert("start_mark".into(), Bookmark { block: id0, offset: 0 });
    d.bookmarks.insert("target_mid".into(), Bookmark { block: id1, offset: 6 });
    d.bookmarks.insert("end_mark".into(), Bookmark { block: id1, offset: 23 });
    d.bookmarks.insert("empty_mark".into(), Bookmark { block: id2, offset: 0 });
    // Also add a cross-reference field to ensure its synthetic _Ref bookmark does not leak into user bookmarks.
    let mut fa = CharAttrs::default();
    fa.field = Some(Field::PageRef(id1));
    let fa = d.attrs.intern(fa);
    d.push_para(&format!("Page {OBJECT_CHAR}"), 0, vec![(0, 0), (5, fa)]);

    let nat = native::load(&native::save_to_vec(&d, &[])).unwrap().doc;
    let dx = docx::read(&docx::write(&d, Vec::new()).unwrap()).unwrap().0;
    let od = odt::read(&odt::write(&d, Vec::new()).unwrap()).unwrap().0;

    for (label, back) in [("native", nat), ("docx", dx), ("odt", od)] {
        let bms: Vec<(String, usize, u32)> = back.live_bookmarks().into_iter().map(|(n, b, o)| (n.to_string(), b, o)).collect();
        assert_eq!(
            bms,
            vec![
                ("empty_mark".into(), b2, 0),
                ("end_mark".into(), b1, 23),
                ("start_mark".into(), b0, 0),
                ("target_mid".into(), b1, 6),
            ],
            "{label} bookmarks"
        );
        let p0 = back.para(b0).unwrap();
        let links: Vec<(String, String)> = p0
            .spans()
            .filter_map(|(s, e, a)| {
                let u = back.attrs.get(a).link.as_ref()?;
                Some((p0.text[s as usize..e as usize].to_string(), u.to_string()))
            })
            .collect();
        assert_eq!(
            links,
            vec![
                ("site".into(), "https://example.org/docs?a=1&b=2".into()),
                ("email".into(), "mailto:team@example.org".into()),
                ("jump".into(), "#target_mid".into()),
            ],
            "{label} hyperlinks"
        );
        // Internal link target resolves via bookmark_pos to the exact mid-paragraph offset.
        let target_name = links[2].1.strip_prefix('#').unwrap();
        assert_eq!(back.bookmark_pos(target_name), Some((b1, 6)), "{label} internal link resolution");
    }
}

#[test]
fn broader_cross_references_round_trip_through_native_docx_and_odt() {
    use officina_text::model::{Bookmark, CaptionKind, CharAttrs, ListKind, ListRef, Note, NoteKind};
    use officina_text::native;

    let mut d = TextDoc::new();
    d.blocks.remove(0);

    // 0: bookmarked paragraph
    let b_bm = d.push_para("Scope and Goals", 0, vec![]);
    let bm_id = d.para(b_bm).unwrap().id;
    d.bookmarks.insert("scope_bm".into(), Bookmark { block: bm_id, offset: 0 });

    // 1: caption paragraph ("Figure \u{FFFC}: System Diagram")
    let mut seq_a = CharAttrs::default();
    seq_a.sequence = Some(CaptionKind::Figure);
    let seq_id = d.attrs.intern(seq_a);
    let b_cap = d.push_para(&format!("Figure {OBJECT_CHAR}: System Diagram"), 0, vec![(0, 0), (7, seq_id), (10, 0)]);
    let cap_id = d.para(b_cap).unwrap().id;

    // 2..=3: numbered list items
    let b_n1 = d.push_para("First Step", 0, vec![]);
    let b_n2 = d.push_para("Second Step", 0, vec![]);
    let lr = Some(ListRef { id: 1, kind: ListKind::Numbered, level: 0 });
    d.blocks.update(b_n1, |b| b.as_para_mut().unwrap().props.list = Some(lr));
    d.blocks.update(b_n2, |b| b.as_para_mut().unwrap().props.list = Some(lr));
    let n2_id = d.para(b_n2).unwrap().id;

    // 4: paragraph anchoring a footnote and an endnote
    let fn_pid = d.new_id();
    let en_pid = d.new_id();
    let fn_id = d.notes.add(Note { kind: NoteKind::Foot, paras: vec![Para::new(fn_pid, "Footnote explanation.", 0)] }).unwrap();
    let en_id = d.notes.add(Note { kind: NoteKind::End, paras: vec![Para::new(en_pid, "Endnote citation.", 0)] }).unwrap();
    let mut fa_fn = CharAttrs::default();
    fa_fn.note = Some(fn_id);
    let a_fn = d.attrs.intern(fa_fn);
    let mut fa_en = CharAttrs::default();
    fa_en.note = Some(en_id);
    let a_en = d.attrs.intern(fa_en);
    let b_notes = d.push_para(&format!("Claim{OBJECT_CHAR} and source{OBJECT_CHAR}."), 0, vec![(0, 0), (5, a_fn), (8, 0), (19, a_en), (22, 0)]);
    let notes_blk = d.para(b_notes).unwrap().id;

    // 5: summary paragraph holding all cross-reference field kinds
    let ref_fields = [
        Field::TextRef(bm_id),
        Field::PageRef(bm_id),
        Field::TextRef(cap_id),
        Field::PageRef(cap_id),
        Field::NumRef(n2_id),
        Field::TextRef(n2_id),
        Field::PageRef(n2_id),
        Field::NoteRef(fn_id),
        Field::PageRef(notes_blk),
        Field::NoteRef(en_id),
    ];
    let mut text = String::new();
    let mut runs = Vec::new();
    for (i, &f) in ref_fields.iter().enumerate() {
        if i > 0 {
            let at = text.len() as u32;
            runs.push((at, 0));
            text.push_str(" | ");
        }
        let mut a = CharAttrs::default();
        a.field = Some(f);
        let aid = d.attrs.intern(a);
        let at = text.len() as u32;
        runs.push((at, aid));
        text.push(OBJECT_CHAR);
    }
    let b_refs = d.push_para(&text, 0, runs);
    d.field_values.insert(Field::PageRef(bm_id), "1".into());
    d.field_values.insert(Field::PageRef(cap_id), "1".into());
    d.field_values.insert(Field::PageRef(n2_id), "1".into());
    d.field_values.insert(Field::PageRef(notes_blk), "1".into());

    let nat = native::load(&native::save_to_vec(&d, &[])).unwrap().doc;
    let dx = docx::read(&docx::write(&d, Vec::new()).unwrap()).unwrap().0;
    let od = odt::read(&odt::write(&d, Vec::new()).unwrap()).unwrap().0;

    for (label, back) in [("native", nat), ("docx", dx), ("odt", od)] {
        let p = back.para(b_refs).expect("refs para");
        let got: Vec<(u8, Option<usize>, String)> = back
            .fields_in(p)
            .into_iter()
            .map(|(_, f)| {
                let (tag, blk) = match f {
                    Field::PageRef(id) => (0, back.index_of(id)),
                    Field::TextRef(id) => (1, back.index_of(id)),
                    Field::NumRef(id) => (2, back.index_of(id)),
                    Field::NoteRef(nid) => (3, back.anchor_of(nid).map(|(b, _)| b)),
                    Field::Citation(_) => (4, None),
                };
                (tag, blk, back.field_text(f))
            })
            .collect();
        let pg = if label == "native" { "?" } else { "1" };
        assert_eq!(
            got,
            vec![
                (1, Some(b_bm), "Scope and Goals".into()),
                (0, Some(b_bm), pg.into()),
                (1, Some(b_cap), "Figure 1: System Diagram".into()),
                (0, Some(b_cap), pg.into()),
                (2, Some(b_n2), "2.".into()),
                (1, Some(b_n2), "Second Step".into()),
                (0, Some(b_n2), pg.into()),
                (3, Some(b_notes), "1".into()),
                (0, Some(b_notes), pg.into()),
                (3, Some(b_notes), "i".into()),
            ],
            "{label} broader cross-references"
        );
        // Synthetic _Ref / _Note bookmarks must not leak into user bookmarks.
        let bms: Vec<String> = back.live_bookmarks().into_iter().map(|(n, _, _)| n.to_string()).collect();
        assert_eq!(bms, vec!["scope_bm".to_string()], "{label} user bookmarks");
    }
}

#[test]
fn footnote_and_endnote_settings_round_trip_through_native_docx_and_odt() {
    use officina_text::model::{
        CharAttrs, Note, NoteKind, NoteNumFormat, NoteOptions, NoteRestart, NoteSeparator, NoteSettings, Section, SectionStart,
    };
    use officina_text::native;

    let mut d = TextDoc::new();
    d.blocks.remove(0);

    let doc_opts = NoteOptions {
        footnote: NoteSettings {
            format: NoteNumFormat::LowerRoman,
            start: 3,
            restart: NoteRestart::Section,
            separator: NoteSeparator::Double,
        },
        endnote: NoteSettings {
            format: NoteNumFormat::UpperLetter,
            start: 2,
            restart: NoteRestart::Continuous,
            separator: NoteSeparator::FullWidth,
        },
    };
    let sec1_opts = NoteOptions {
        footnote: NoteSettings {
            format: NoteNumFormat::Symbol,
            start: 1,
            restart: NoteRestart::Page,
            separator: NoteSeparator::None,
        },
        endnote: NoteSettings {
            format: NoteNumFormat::UpperRoman,
            start: 5,
            restart: NoteRestart::Section,
            separator: NoteSeparator::Standard,
        },
    };
    d.settings.notes = doc_opts;

    let add_note_para = |d: &mut TextDoc, text: &str, kind: NoteKind, body: &str| -> (usize, u32) {
        let pid = d.new_id();
        let nid = d.notes.add(Note { kind, paras: vec![Para::new(pid, body, 0)] }).unwrap();
        let mut a = CharAttrs::default();
        a.note = Some(nid);
        let aid = d.attrs.intern(a);
        let full = format!("{text}{OBJECT_CHAR}");
        let b = d.push_para(&full, 0, vec![(0, 0), (text.len() as u32, aid)]);
        (b, nid)
    };

    // Section 0 (doc settings): footnotes iii, iv; endnote B
    let (_, fn0a) = add_note_para(&mut d, "S0 FnA", NoteKind::Foot, "First foot");
    let (_, fn0b) = add_note_para(&mut d, "S0 FnB", NoteKind::Foot, "Second foot");
    let (_, en0) = add_note_para(&mut d, "S0 EnA", NoteKind::End, "First end");

    // Section 1 (override): footnotes *, †; endnote V
    let (s1_b, fn1a) = add_note_para(&mut d, "S1 FnA", NoteKind::Foot, "Third foot");
    d.blocks.update(s1_b, |b| {
        b.as_para_mut().unwrap().props.section = Some(Section { start: SectionStart::NextPage, notes: Some(sec1_opts), ..Section::default() });
    });
    let (_, fn1b) = add_note_para(&mut d, "S1 FnB", NoteKind::Foot, "Fourth foot");
    let (_, en1) = add_note_para(&mut d, "S1 EnA", NoteKind::End, "Second end");

    // Section 2 (back to doc settings, Section restart -> iii)
    let (s2_b, fn2) = add_note_para(&mut d, "S2 FnA", NoteKind::Foot, "Fifth foot");
    d.blocks.update(s2_b, |b| {
        b.as_para_mut().unwrap().props.section = Some(Section { start: SectionStart::NextPage, notes: None, ..Section::default() });
    });

    // Cross-reference to fn1b (whose ordinal restarted inside Section 1)
    let mut ref_a = CharAttrs::default();
    ref_a.field = Some(Field::NoteRef(fn1b));
    let ref_aid = d.attrs.intern(ref_a);
    let b_ref = d.push_para(&format!("See note {OBJECT_CHAR}"), 0, vec![(0, 0), (9, ref_aid)]);

    let orig_labels = [fn0a, fn0b, en0, fn1a, fn1b, en1, fn2].map(|id| d.note_label(id));
    assert_eq!(orig_labels, ["iii", "iv", "B", "*", "†", "V", "iii"]);

    let nat = native::load(&native::save_to_vec(&d, &[])).unwrap().doc;
    let dx = docx::read(&docx::write(&d, Vec::new()).unwrap()).unwrap().0;
    let od = odt::read(&odt::write(&d, Vec::new()).unwrap()).unwrap().0;

    for (label, back) in [("native", nat), ("docx", dx), ("odt", od)] {
        assert_eq!(back.settings.notes, doc_opts, "{label} doc note settings");
        let s1 = back.para(s1_b).unwrap().props.section.expect("section 1 present").notes.expect("section 1 notes");
        assert_eq!(
            (s1.footnote.format, s1.footnote.start, s1.footnote.restart, s1.endnote.format, s1.endnote.start, s1.endnote.restart),
            (sec1_opts.footnote.format, sec1_opts.footnote.start, sec1_opts.footnote.restart, sec1_opts.endnote.format, sec1_opts.endnote.start, sec1_opts.endnote.restart),
            "{label} section 1 note settings"
        );
        if label != "docx" {
            assert_eq!(s1, sec1_opts, "{label} section 1 separators");
        }
        // Check all 7 note labels in document order.
        let mut got_labels = Vec::new();
        for b in back.blocks.iter() {
            if let Some(p) = b.as_para() {
                for (_, _, a) in p.spans() {
                    if let Some(nid) = back.attrs.get(a).note {
                        got_labels.push(back.note_label(nid));
                    }
                }
            }
        }
        assert_eq!(got_labels, orig_labels, "{label} note labels");
        let ref_p = back.para(b_ref).unwrap();
        let fields = back.fields_in(ref_p);
        assert_eq!(fields.len(), 1, "{label} note ref count");
        assert_eq!(back.field_text(fields[0].1), "†", "{label} note ref text");
    }
}

fn settle_doc(d: &mut TextDoc, p: &mut officina_text::paginate::Paginator, c: &mut officina_text::layout::LayoutCache) {
    use officina_text::layout::FixedFonts;
    for _ in 0..=fields::MAX_ROUNDS {
        assert!(p.run(d, c, &FixedFonts, usize::MAX));
        let ch = fields::resolve(d, p.pages());
        let (Some(&a), Some(&b)) = (ch.first(), ch.last()) else { return };
        p.edit(d, c, &FixedFonts, officina_text::model::Edit { first: a, last: b + 1, delta: 0 });
    }
}

#[test]
fn index_entries_and_generated_index_round_trip_native_docx_odt() {
    use officina_text::layout::LayoutCache;
    use officina_text::model::{CharAttrs, IndexEntry};
    use officina_text::native;
    use officina_text::paginate::Paginator;
    let mut d = TextDoc::new();
    d.blocks.remove(0);

    let xe_algo = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("Algorithms", None), ..Default::default() });
    let xe_sort = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("Algorithms", Some("quicksort")), ..Default::default() });
    let xe_kern = d.attrs.intern(CharAttrs { index_entry: IndexEntry::new("Kernel", None), ..Default::default() });

    d.push_para(&format!("Algorithms{OBJECT_CHAR} are fundamental."), 0, vec![(0, 0), (10, xe_algo), (13, 0)]);
    for _ in 0..8 {
        d.push_para(&"filler words for paging across sheets ".repeat(25), 0, vec![]);
    }
    d.push_para(&format!("Quicksort{OBJECT_CHAR} and Kernel{OBJECT_CHAR} topics."), 0, vec![(0, 0), (9, xe_sort), (12, 0), (23, xe_kern), (26, 0)]);

    let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
    settle_doc(&mut d, &mut p, &mut c);
    let end_at = d.blocks.len();
    for op in fields::index_ops_with(&mut d, end_at, Some(p.pages())) {
        Op::apply(op, &mut d);
    }
    settle_doc(&mut d, &mut p, &mut c);

    let nat = native::load(&native::save_to_vec(&d, &[])).unwrap().doc;
    let dx = docx::read(&docx::write(&d, Vec::new()).unwrap()).unwrap().0;
    let od = odt::read(&odt::write(&d, Vec::new()).unwrap()).unwrap().0;

    for (label, mut back) in [("native", nat), ("docx", dx), ("odt", od)] {
        let marks = fields::index_marks(&back);
        assert_eq!(marks.len(), 3, "{label}: expected 3 XE marks, got {marks:?}");
        assert_eq!(marks[0].entry, IndexEntry::new("Algorithms", None).unwrap(), "{label} mark 0");
        assert_eq!(marks[1].entry, IndexEntry::new("Algorithms", Some("quicksort")).unwrap(), "{label} mark 1");
        assert_eq!(marks[2].entry, IndexEntry::new("Kernel", None).unwrap(), "{label} mark 2");

        let (first, end) = fields::index_list_range(&back, None).unwrap_or_else(|| panic!("{label}: missing generated index"));
        assert_eq!(end - first, 5, "{label}: A, Algorithms, quicksort, K, Kernel");

        let (mut bc, mut bp) = (LayoutCache::default(), Paginator::new(&back));
        settle_doc(&mut back, &mut bp, &mut bc);

        assert_eq!(back.para(first).unwrap().props.index_list, Some(0), "{label} group A");
        assert_eq!(back.para(first).unwrap().text, "A", "{label} group A text");
        let p_algo = back.para(first + 1).unwrap();
        assert_eq!(p_algo.props.index_list, Some(1), "{label} main entry");
        let f_algo = back.fields_in(p_algo);
        assert_eq!(f_algo.len(), 1, "{label} Algorithms page ref");
        assert_eq!(back.field_text(f_algo[0].1), "1", "{label} Algorithms page 1");
        assert!(back.index_target(p_algo).is_some(), "{label} Algorithms target");

        let p_sub = back.para(first + 2).unwrap();
        assert_eq!(p_sub.props.index_list, Some(2), "{label} subentry");
        let f_sub = back.fields_in(p_sub);
        assert_eq!(f_sub.len(), 1, "{label} quicksort page ref");
        assert_ne!(back.field_text(f_sub[0].1), "1", "{label} quicksort on later page");
        assert!(back.index_target(p_sub).is_some(), "{label} quicksort target");

        assert_eq!(back.para(first + 3).unwrap().props.index_list, Some(0), "{label} group K");
        let p_kern = back.para(first + 4).unwrap();
        assert_eq!(p_kern.props.index_list, Some(1), "{label} Kernel entry");
        assert!(back.index_target(p_kern).is_some(), "{label} Kernel target");
    }
}

#[test]
fn citations_sources_and_bibliography_round_trip_native_docx_odt() {
    use officina_text::layout::LayoutCache;
    use officina_text::model::{BibSource, BibStyle, CharAttrs, SourceKind};
    use officina_text::native;
    use officina_text::paginate::Paginator;
    let mut d = TextDoc::new();
    d.blocks.remove(0);
    d.settings.bib_style = BibStyle::Ieee;

    let s1 = BibSource {
        tag: "Knu97".into(),
        kind: SourceKind::Book,
        author: "Knuth, Donald E.".into(),
        title: "The Art of Computer Programming".into(),
        year: "1997".into(),
        publisher: "Addison-Wesley".into(),
        journal: "".into(),
        url: "".into(),
    };
    let s2 = BibSource {
        tag: "Lam78".into(),
        kind: SourceKind::Article,
        author: "Lamport, Leslie".into(),
        title: "Time, Clocks, and the Ordering of Events".into(),
        year: "1978".into(),
        publisher: "ACM".into(),
        journal: "Communications of the ACM".into(),
        url: "https://example.org/lam78".into(),
    };
    let s3 = BibSource {
        tag: "Uncited2025".into(),
        kind: SourceKind::Report,
        author: "Doe, Jane".into(),
        title: "Background Notes".into(),
        year: "2025".into(),
        publisher: "Atrium Lab".into(),
        journal: "".into(),
        url: "".into(),
    };
    let id1 = d.sources.add(s1.clone()).unwrap();
    let id2 = d.sources.add(s2.clone()).unwrap();
    let _id3 = d.sources.add(s3.clone()).unwrap();

    let c2 = d.attrs.intern(CharAttrs { field: Some(Field::Citation(id2)), ..Default::default() });
    let c1 = d.attrs.intern(CharAttrs { field: Some(Field::Citation(id1)), ..Default::default() });
    d.push_para(&format!("Lamport {OBJECT_CHAR} precedes Knuth {OBJECT_CHAR} here."), 0, vec![(0, 0), (8, c2), (11, 0), (27, c1), (30, 0)]);

    let (mut c, mut p) = (LayoutCache::default(), Paginator::new(&d));
    settle_doc(&mut d, &mut p, &mut c);
    assert_eq!(d.field_text(Field::Citation(id2)), "[1]");
    assert_eq!(d.field_text(Field::Citation(id1)), "[2]");
    let end_at = d.blocks.len();
    for op in fields::bib_ops(&mut d, end_at) {
        Op::apply(op, &mut d);
    }

    let nat = native::load(&native::save_to_vec(&d, &[])).unwrap().doc;
    let dx = docx::read(&docx::write(&d, Vec::new()).unwrap()).unwrap().0;
    let od = odt::read(&odt::write(&d, Vec::new()).unwrap()).unwrap().0;

    for (label, mut back) in [("native", nat), ("docx", dx), ("odt", od)] {
        assert_eq!(back.settings.bib_style, BibStyle::Ieee, "{label} bib style");
        assert_eq!(back.live_sources().len(), 3, "{label} all 3 sources preserved including uncited");
        let (_, got_s2) = back.source_by_tag("Lam78").unwrap_or_else(|| panic!("{label} missing Lam78"));
        assert_eq!(got_s2.title.as_ref(), "Time, Clocks, and the Ordering of Events", "{label} Lam78 title");
        assert_eq!(got_s2.journal.as_ref(), "Communications of the ACM", "{label} Lam78 journal");
        assert_eq!(got_s2.url.as_ref(), "https://example.org/lam78", "{label} Lam78 url");

        let p0 = back.para(0).unwrap();
        let cites = back.fields_in(p0);
        assert_eq!(cites.len(), 2, "{label} 2 inline citation fields");
        let (mut bc, mut bp) = (LayoutCache::default(), Paginator::new(&back));
        settle_doc(&mut back, &mut bp, &mut bc);
        assert_eq!(back.field_text(cites[0].1), "[1]", "{label} first IEEE citation");
        assert_eq!(back.field_text(cites[1].1), "[2]", "{label} second IEEE citation");

        let (bf, be) = fields::bib_range(&back, None).unwrap_or_else(|| panic!("{label} missing bibliography range"));
        assert_eq!(be - bf, 3, "{label} 3 bibliography paragraphs");
        assert!(back.para(bf).unwrap().text.starts_with("[1] L. Lamport"), "{label} first bib entry");
        assert!(back.para(bf + 1).unwrap().text.starts_with("[2] D. E. Knuth"), "{label} second bib entry");

        // Switch style to APA after round-trip: live citations reformat cleanly!
        let mut s = back.settings.clone();
        s.bib_style = BibStyle::Apa;
        Op::apply(officina_text::ops::TextOp::SetSettings { settings: s }, &mut back);
        settle_doc(&mut back, &mut bp, &mut bc);
        assert_eq!(back.field_text(cites[0].1), "(Lamport, 1978)", "{label} APA reformat");
        assert_eq!(back.field_text(cites[1].1), "(Knuth, 1997)", "{label} APA reformat 2");
    }
}
