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
