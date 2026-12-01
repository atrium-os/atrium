use std::sync::Arc;

use officina_convert::{docx, mail_merge, odt, rtf, xlsx, zip::Archive};
use officina_core::history::Op;
use officina_grid::{CellAddr, Input, Workbook};
use officina_text::docprops::{DocProps, EditRestriction, RestrictionMode};
use officina_text::model::{Align, CharAttrs, HeaderFooter, ImageData, Note, NoteKind, ObjectRef, Para, ParaProps, Revision, TextDoc, OBJECT_CHAR};
use officina_text::ops::{Fragment, TextOp};

#[test]
fn docx_dotx_odt_rtf_round6_roundtrip() {
    let mut d = TextDoc::new();
    d.blocks.remove(0);

    let mut props = DocProps::default();
    props.title = "Round 6 Spec".into();
    props.subject = "Review and Mail Merge".into();
    props.author = "Alice".into();
    props.keywords = "officina,write,round6".into();
    props.category = "Design".into();
    props.comments = "Checked by review".into();
    props.marked_final = true;
    props.protection = Some(EditRestriction::with_salt(
        RestrictionMode::TrackedChangesOnly,
        "unlock99",
        [3u8; 16],
    ));
    d.props = props.clone();

    let (ann, rev_ops) = d.add_revision_ops(Revision {
        set: 1,
        author: "Ann".into(),
        date: "2026-11-30T10:00:00Z".into(),
        name: "".into(),
    });
    for op in rev_ops {
        op.apply(&mut d);
    }

    let png = {
        let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        v.extend_from_slice(&16u32.to_be_bytes());
        v.extend_from_slice(&16u32.to_be_bytes());
        v.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        v
    };
    let img = d.images.add(ImageData { bytes: Arc::from(png), width: 16, height: 16 });
    let pic = d.attrs.intern(CharAttrs {
        object: Some(ObjectRef { image: img, width: 720, height: 720, float: None, shape: false }),
        alt: Some("Company Logo".into()),
        ..Default::default()
    });
    let mf = d.attrs.intern(CharAttrs { merge_field: Some("CustomerName".into()), ..Default::default() });
    d.push_para(
        &format!("Dear \u{FFFC}, see \u{FFFC}."),
        0,
        vec![(0, 0), (5, mf), (8, 0), (14, pic), (17, 0)],
    );

    // Tracked paragraph formatting change on paragraph 0.
    let mut p0_props = d.para(0).unwrap().props.clone();
    p0_props.align = Some(Align::Center);
    for op in d.tracked_para_ops(0, 0, p0_props, ann) {
        op.apply(&mut d);
    }

    // Footnote with tracked insertion and tracked deletion.
    let ann_a = d.with_rev(0, ann);
    let nid = d.notes.len() as u32;
    let np = Para {
        id: d.new_id(),
        text: "Note ins del".into(),
        runs: vec![(0, 0), (5, ann_a), (8, 0)],
        style: 0,
        props: ParaProps::default(),
    };
    let mut note_paras = vec![np];
    d.make_para_deletions(&mut note_paras, vec![((0, 9), (0, 12), ann)]);
    TextOp::SetNote { id: nid, note: Some(Note { kind: NoteKind::Foot, paras: note_paras }) }.apply(&mut d);
    let na = d.attrs.intern(CharAttrs { note: Some(nid), ..Default::default() });
    TextOp::Splice { block: 0, at: 18, del: 0, ins: Fragment { text: OBJECT_CHAR.to_string(), runs: vec![(0, na)] } }.apply(&mut d);

    // Header with tracked insertion and tracked deletion.
    let mut hdr_paras = vec![Para {
        id: d.new_id(),
        text: "Header add drop".into(),
        runs: vec![(0, 0), (7, ann_a), (10, 0)],
        style: 0,
        props: ParaProps::default(),
    }];
    d.make_para_deletions(&mut hdr_paras, vec![((0, 11), (0, 15), ann)]);
    d.header = Some(HeaderFooter { text: "Header add ".into(), align: Align::Start, paras: hdr_paras });

    // DOCX roundtrip
    let docx_bytes = docx::write(&d, Vec::new()).unwrap();
    let (back_docx, _) = docx::read(&docx_bytes).unwrap();
    assert_eq!(back_docx.props.title, "Round 6 Spec");
    assert_eq!(back_docx.props.author, "Alice");
    assert!(back_docx.props.marked_final);
    assert!(back_docx.props.protection.as_ref().unwrap().verify("unlock99"));
    assert_eq!(back_docx.props.protection.as_ref().unwrap().mode, RestrictionMode::TrackedChangesOnly);
    let bp0 = back_docx.para(0).unwrap();
    assert_eq!(bp0.props.align, Some(Align::Center));
    assert!(bp0.props.fmt.is_some());
    assert_eq!(bp0.text, "Dear \u{FFFC}, see \u{FFFC}.\u{FFFC}");
    let mf_found = bp0.spans().any(|(_, _, a)| back_docx.attrs.get(a).merge_field.as_deref() == Some("CustomerName"));
    assert!(mf_found, "MERGEFIELD lost in DOCX roundtrip");
    let alt_found = bp0.spans().any(|(_, _, a)| back_docx.attrs.get(a).alt.as_deref() == Some("Company Logo"));
    assert!(alt_found, "alt text lost in DOCX roundtrip");
    assert!(!back_docx.scoped_edits().iter().filter(|se| matches!(se.scope, officina_text::track::ChangeScope::Note(_))).collect::<Vec<_>>().is_empty());
    assert!(!back_docx.scoped_edits().iter().filter(|se| matches!(se.scope, officina_text::track::ChangeScope::Margin(_))).collect::<Vec<_>>().is_empty());

    // DOTX template export + archive check + open
    let dotx_bytes = docx::write_template(&d, Vec::new()).unwrap();
    let arch = Archive::open(&dotx_bytes).unwrap();
    let ct = String::from_utf8(arch.read_name("[Content_Types].xml").unwrap().unwrap()).unwrap();
    assert!(ct.contains("wordprocessingml.template.main+xml"));
    let (back_dotx, _) = docx::read(&dotx_bytes).unwrap();
    assert_eq!(back_dotx.props.title, "Round 6 Spec");

    // ODT roundtrip
    let odt_bytes = odt::write(&d, Vec::new()).unwrap();
    let (back_odt, _) = odt::read(&odt_bytes).unwrap();
    assert_eq!(back_odt.props.title, "Round 6 Spec");
    assert_eq!(back_odt.props.category, "Design");
    assert!(back_odt.props.marked_final);
    assert_eq!(back_odt.props.protection.as_ref().unwrap().mode, RestrictionMode::TrackedChangesOnly);
    let op0 = back_odt.para(0).unwrap();
    assert_eq!(op0.props.align, Some(Align::Center));
    assert!(op0.props.fmt.is_some());
    assert!(op0.spans().any(|(_, _, a)| back_odt.attrs.get(a).merge_field.as_deref() == Some("CustomerName")));
    assert!(op0.spans().any(|(_, _, a)| back_odt.attrs.get(a).alt.as_deref() == Some("Company Logo")));

    // RTF roundtrip
    let rtf_bytes = rtf::write(&d, Vec::new()).unwrap();
    let (back_rtf, _) = rtf::read(&rtf_bytes).unwrap();
    assert_eq!(back_rtf.props.title, "Round 6 Spec");
    assert_eq!(back_rtf.props.author, "Alice");
    let rp0 = back_rtf.para(0).unwrap();
    assert!(rp0.spans().any(|(_, _, a)| back_rtf.attrs.get(a).merge_field.as_deref() == Some("CustomerName")));
}

#[test]
fn workbook_and_csv_mail_merge_sources() {
    let mut wb = Workbook::new();
    let s = wb.add_sheet("Recipients").unwrap();
    wb.set(CellAddr::new(s, 0, 0), &Input::typed("Name")).unwrap();
    wb.set(CellAddr::new(s, 0, 1), &Input::typed("Balance")).unwrap();
    wb.set(CellAddr::new(s, 1, 0), &Input::typed("Alice")).unwrap();
    wb.set(CellAddr::new(s, 1, 1), &Input::typed("42.5")).unwrap();
    wb.set(CellAddr::new(s, 2, 0), &Input::typed("Bob")).unwrap();
    wb.set(CellAddr::new(s, 2, 1), &Input::typed("99")).unwrap();

    let xlsx_bytes = xlsx::write(&wb, Vec::new()).unwrap();
    let wb_back = xlsx::read(&xlsx_bytes).unwrap().0;
    let src = mail_merge::source_from_workbook(&wb_back, "list.xlsx").unwrap();
    assert_eq!(src.headers, vec!["Name", "Balance"]);
    assert_eq!(src.rows.len(), 2);
    assert_eq!(src.rows[0][0], "Alice");

    let csv_src = mail_merge::load_merge_source_bytes("csv", b"Name,City\nAda,London\n", "ada.csv", None).unwrap();
    assert_eq!(csv_src.headers, vec!["Name", "City"]);
    assert_eq!(csv_src.rows, vec![vec!["Ada", "London"]]);
}

#[test]
fn tracked_note_insertions_round_trip_through_odt() {
    let mut d = TextDoc::new();
    d.blocks.remove(0);
    let (rev, ops) = d.add_revision_ops(Revision {
        set: 1,
        author: "User2".into(),
        date: "2026-11-30T15:32:00Z".into(),
        name: "".into(),
    });
    for op in ops {
        op.apply(&mut d);
    }
    let fn_pid = d.new_id();
    let fn_id = d.notes.add(Note {
        kind: NoteKind::Foot,
        paras: vec![Para::new(fn_pid, "Foot body", 0)],
    }).unwrap();
    let en_pid = d.new_id();
    let en_id = d.notes.add(Note {
        kind: NoteKind::End,
        paras: vec![Para::new(en_pid, "End body", 0)],
    }).unwrap();
    let a_fn = d.attrs.intern(CharAttrs { rev: Some(rev), note: Some(fn_id), ..Default::default() });
    let a_en = d.attrs.intern(CharAttrs { rev: Some(rev), note: Some(en_id), ..Default::default() });
    d.push_para(&format!("Text{OBJECT_CHAR}"), 0, vec![(0, 0), (4, a_fn)]);
    d.push_para(&format!("text{OBJECT_CHAR}"), 0, vec![(0, 0), (4, a_en)]);

    let odt_bytes = odt::write(&d, Vec::new()).unwrap();
    let (back, _) = odt::read(&odt_bytes).unwrap();
    assert_eq!(back.edits().len(), 2, "edits={:?}", back.edits());
}

#[test]
fn doc_auto_hyphenation_from_dop() {
    let base_doc = officina_convert::doc::sample::document(None);
    let cfb = officina_convert::cfb::Cfb::open(&base_doc).unwrap();
    let mut word = cfb.stream("WordDocument").unwrap();
    let mut table = cfb.stream("0Table").unwrap();
    // Append a 12-byte DOP with fAutoHyphen (byte 5 bit 0x10) set and point fibRgFcLcb97[31] to it.
    let dop_at = table.len() as u32;
    let mut dop = vec![0u8; 12];
    dop[5] = 0x10;
    table.extend_from_slice(&dop);
    // fibRgFcLcb97 starts after base(32) + fibRgW(2+28) + fibRgLw(2+88) + cslw(2) = 154 bytes.
    let fc_dop = 154 + 31 * 8;
    word[fc_dop..fc_dop + 4].copy_from_slice(&dop_at.to_le_bytes());
    word[fc_dop + 4..fc_dop + 8].copy_from_slice(&(dop.len() as u32).to_le_bytes());
    let doc_bytes = officina_convert::cfb::write(&[("WordDocument", &word), ("0Table", &table)]);
    let (loaded, _) = officina_convert::doc::read(&doc_bytes, None).unwrap();
    assert!(loaded.settings.hyphenate);
}
