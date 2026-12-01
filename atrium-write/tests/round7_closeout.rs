//! Round 7 close-out end-to-end gate covering Rounds 1–6:
//! open, edit across toolbars/review/equations/mail-merge, save to
//! `.owrite`, `.docx`, `.odt`, `.rtf`, `.dotx`, and `.pdf`, reopen via
//! the sandboxed `officina-convert` worker, and verify hostile input handling.

use std::path::PathBuf;
use std::process::Command;

use atrium_write::app::{Cmd, Ui, Write, INSERT};
use atrium_write::doc::Doc;
use atrium_write::files::{encode, format_of, load_merge_source, load_with, Format};
use atrium_write::page_look::LookCmd;
use atrium_write::para::{ParaCmd, ParaField, ParaKind};
use atrium_write::refs::RefCmd;
use atrium_write::table::TableCmd;
use atrium_write::tools_bar::ToolCmd;
use officina_core::history::Op;
use officina_text::accessibility::audit;
use officina_text::inspector::{inspect, remove_categories_ops, InspectorCategory};
use officina_text::layout::PinnedFonts;
use officina_text::model::Align;
use officina_text::track::ReviewView;
use pergola::text_edit::TextEdit;
use pergola::widgets::ScrollState;
use pergola::Mutable;
use pergola_richtext::editor::Toggle;
use pergola_richtext::Pos;

fn ensure_converter() {
    if std::env::var_os("OFFICINA_CONVERT").is_some() {
        return;
    }
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../officina-convert");
    let st = Command::new(env!("CARGO"))
        .args(["build", "-q", "--release", "--bin", "officina-convert"])
        .current_dir(&dir)
        .status()
        .unwrap();
    assert!(st.success());
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("target"));
    std::env::set_var("OFFICINA_CONVERT", target.join("release/officina-convert"));
}

fn drive(w: &Write, cmd: Cmd) {
    w.cmds.lock().unwrap().push(cmd);
    let _ = w.take_cmds();
}

#[test]
fn round1_through_6_open_edit_save_reopen_and_pdf() {
    ensure_converter();

    // 1. Create a template (.dotx), open it as a fresh untitled document, and verify template behavior.
    let tmpl_doc = Doc::from_text("memo.txt", b"Quarterly Review\nSummary paragraph.\n").unwrap();
    tmpl_doc.ed.borrow_mut().doc.props.title = "Q4 Memo".into();
    let dotx_bytes = encode(&tmpl_doc, Format::Dotx);
    let opened = load_with("memo.dotx", &dotx_bytes, None).unwrap();
    assert!(opened.from_template);
    assert_eq!(opened.name, "memo.owrite");

    let w = Write::new(
        opened,
        Mutable::new(ScrollState::default()),
        Mutable::new(Ui::default()),
        Mutable::new(0u64),
        (1280.0, 800.0),
    );

    // 2. Round 1: character formatting (bold, small caps).
    w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 0), false);
    w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(0, 9), true);
    drive(&w, Cmd::Toggle(Toggle::Bold));
    drive(&w, Cmd::Toggle(Toggle::SmallCaps));

    // 3. Round 2: paragraph alignment & Paragraph… spacing step.
    w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(1, 0), false);
    drive(&w, Cmd::Align(Align::Center));
    drive(&w, Cmd::Para(ParaCmd::Open(ParaKind::Paragraph)));
    drive(&w, Cmd::Para(ParaCmd::Step(ParaField::SpaceAfter, true)));
    drive(&w, Cmd::Para(ParaCmd::Close));

    // 4. Round 3: insert a table via Insert menu and add a row via Table Tools.
    let tbl_i = INSERT.iter().position(|l| *l == "Table").unwrap();
    drive(&w, Cmd::insert(tbl_i));
    let tt_i = INSERT.iter().position(|l| *l == "Table Tools…").unwrap();
    drive(&w, Cmd::insert(tt_i));
    drive(&w, Cmd::Para(ParaCmd::Table(TableCmd::RowBelow)));
    drive(&w, Cmd::Para(ParaCmd::Close));
    assert!(
        w.doc
            .borrow()
            .ed
            .borrow()
            .doc
            .blocks
            .iter()
            .filter_map(|b| b.as_para())
            .any(|p| p.props.cell.is_some()),
        "expected table cells"
    );

    // 5. Round 4: Page Background (colour + watermark).
    let pb_i = INSERT.iter().position(|l| *l == "Page Background…").unwrap();
    drive(&w, Cmd::insert(pb_i));
    drive(&w, Cmd::Para(ParaCmd::Look(LookCmd::Color(3))));
    drive(&w, Cmd::Para(ParaCmd::Look(LookCmd::Words(2)))); // CONFIDENTIAL
    drive(&w, Cmd::Para(ParaCmd::Close));

    // 6. Round 5: bookmark + equation.
    let end_blk = w.doc.borrow().ed.borrow().doc.blocks.len() - 1;
    let end_len = w.doc.borrow().ed.borrow().doc.para(end_blk).unwrap().text.len() as u32;
    w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(end_blk, end_len), false);
    drive(&w, Cmd::Refs(RefCmd::BookmarkOpen));
    w.refs_ui.bm_name.set(TextEdit::new("sec_eq"));
    drive(&w, Cmd::Refs(RefCmd::BookmarkAdd));
    drive(&w, Cmd::Refs(RefCmd::Close));

    let eq_i = INSERT.iter().position(|l| *l == "Equation…").unwrap();
    drive(&w, Cmd::insert(eq_i));
    w.refs_ui.eq_linear.set(TextEdit::new("x = (-b ± √(b^2-4ac))/(2a)"));
    drive(&w, Cmd::Refs(RefCmd::EquationApply));
    drive(&w, Cmd::Refs(RefCmd::Close));
    assert!(
        w.doc
            .borrow()
            .ed
            .borrow()
            .doc
            .blocks
            .iter()
            .filter_map(|b| b.as_para())
            .any(|p| p.runs.iter().any(|r| w.doc.borrow().ed.borrow().doc.attrs.get(r.1).equation.is_some())),
        "expected equation in doc"
    );

    // 7. Round 6: Track Changes, Document Properties, Mail Merge, Review view switcher, Inspector & Accessibility.
    drive(&w, Cmd::TrackToggle);
    drive(&w, Cmd::Tool(ToolCmd::PropsOpen));
    w.tool_inputs.prop_title.set(TextEdit::new("Closeout Report"));
    w.tool_inputs.prop_author.set(TextEdit::new("Write R7"));
    w.tool_inputs.prop_keywords.set(TextEdit::new("atrium,write,r7"));
    drive(&w, Cmd::Tool(ToolCmd::PropsApply));
    drive(&w, Cmd::Tool(ToolCmd::PropsClose));

    let src = load_merge_source("recipients.csv", b"Name,Role\nAda,Lead\n").unwrap();
    w.load_merge_source(src, "recipients.csv");
    let b_last = w.doc.borrow().ed.borrow().doc.blocks.len() - 1;
    let b_last_len = w.doc.borrow().ed.borrow().doc.para(b_last).unwrap().text.len() as u32;
    w.doc.borrow().ed.borrow_mut().set_caret(Pos::new(b_last, b_last_len), false);
    drive(&w, Cmd::Tool(ToolCmd::MailMergeInsertField(0)));
    drive(&w, Cmd::Tool(ToolCmd::MailMergePreviewToggle));
    assert_eq!(w.doc.borrow().ed.borrow().doc.merge_field_text("Name"), "Ada");
    drive(&w, Cmd::Tool(ToolCmd::MailMergePreviewToggle));

    drive(&w, Cmd::ReviewOpen);
    drive(&w, Cmd::Tool(ToolCmd::ReviewView(ReviewView::Original)));
    assert!(w.is_body_locked());
    drive(&w, Cmd::Tool(ToolCmd::ReviewView(ReviewView::NoMarkup)));
    drive(&w, Cmd::Tool(ToolCmd::ReviewView(ReviewView::All)));
    assert!(!w.is_body_locked());
    drive(&w, Cmd::ReviewClose);

    let _issues = audit(&w.doc.borrow().ed.borrow().doc);
    let findings = inspect(&w.doc.borrow().ed.borrow().doc);
    assert!(!findings.is_empty());

    // 8. Save across .owrite, .docx, .odt, .rtf, and reopen each in a fresh Doc!
    for (fname, fmt) in [
        ("out.owrite", Format::Native),
        ("out.docx", Format::Docx),
        ("out.odt", Format::Odt),
        ("out.rtf", Format::Rtf),
    ] {
        assert_eq!(format_of(fname), fmt);
        let bytes = encode(&w.doc.borrow(), fmt);
        let reopened = load_with(fname, &bytes, None).unwrap();
        let d = &reopened.ed.borrow().doc;
        assert_eq!(d.props.title, "Closeout Report", "{fname}");
        assert_eq!(d.props.author, "Write R7", "{fname}");
        assert!(d.plain_text().contains("Quarterly"), "{fname}");
        assert!(
            d.merge_fields_present().iter().any(|m| m == "Name"),
            "{fname}: missing merge field Name: {:?}",
            d.merge_fields_present()
        );
        if fmt != Format::Rtf {
            let has_eq = d
                .blocks
                .iter()
                .filter_map(|b| b.as_para())
                .any(|p| p.runs.iter().any(|r| d.attrs.get(r.1).equation.is_some()));
            assert!(has_eq, "{fname}: equation missing on reopen");
        }
    }

    // 9. PDF export with bookmarks, Tagged PDF, and PDF/A-2b.
    let fonts = PinnedFonts::new().unwrap();
    let snapshot = w.doc.borrow().ed.borrow().doc.clone();
    let opts = officina_pdf::ExportOptions {
        info: officina_pdf::Info { title: snapshot.props.title.clone() },
        author: snapshot.props.author.clone(),
        subject: "Round 7".into(),
        keywords: snapshot.props.keywords.clone(),
        lang: "en-US".into(),
        bookmarks: true,
        tagged: true,
        pdfa_2b: true,
        page_range: None,
    };
    let (pdf, stats) =
        officina_pdf::export_with(&snapshot, &fonts, &fonts, &opts, Vec::new(), &mut |_, _| {})
            .unwrap();
    assert!(pdf.starts_with(b"%PDF-1."), "missing PDF header");
    assert!(stats.pages >= 1);
    let pdf_text = String::from_utf8_lossy(&pdf);
    assert!(pdf_text.contains("/StructTreeRoot"));
    assert!(pdf_text.contains("/OutputIntents"));

    // 10. Inspector cleanup removes properties/bookmarks in one step.
    let mut doc_copy = snapshot;
    let ops = remove_categories_ops(
        &mut doc_copy,
        &[InspectorCategory::DocProperties, InspectorCategory::Bookmarks],
    );
    assert!(!ops.is_empty());
    for op in ops {
        op.apply(&mut doc_copy);
    }
    assert!(doc_copy.props.title.is_empty());
    assert!(doc_copy.bookmarks.is_empty());
}

#[test]
fn hostile_and_malformed_multi_format_inputs_fail_cleanly() {
    ensure_converter();
    let garbage = [
        ("bad.docx", b"not a zip archive".as_slice()),
        ("bad.dotx", b"PK\x03\x04truncated".as_slice()),
        ("bad.odt", b"PK\x03\x04corrupt".as_slice()),
        ("bad.rtf", b"not an rtf stream".as_slice()),
        ("bad.doc", b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1bad".as_slice()),
        ("bad.owrite", b"OFFC\x00\x00\x00\x00bad".as_slice()),
    ];
    for (name, bytes) in garbage {
        assert!(load_with(name, bytes, None).is_err(), "{name} should fail cleanly");
    }
}
