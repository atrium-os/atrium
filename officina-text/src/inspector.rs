//! Document Inspector: inventory and one-step undoable removal of hidden/review metadata.

use crate::docprops::DocProps;
use crate::model::{TextDoc, OBJECT_CHAR};
use crate::ops::{Fragment, TextOp};
use crate::track::Resolve;

/// Categories inspected and selectively removable before sharing a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InspectorCategory {
    Comments,
    TrackedChanges,
    DocProperties,
    HiddenText,
    HeadersFootersWatermarks,
    Notes,
    Conflicts,
    Bookmarks,
}

impl InspectorCategory {
    pub const ALL: [Self; 8] = [
        Self::Comments,
        Self::TrackedChanges,
        Self::DocProperties,
        Self::HiddenText,
        Self::HeadersFootersWatermarks,
        Self::Notes,
        Self::Conflicts,
        Self::Bookmarks,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Comments => "Comments",
            Self::TrackedChanges => "Tracked changes",
            Self::DocProperties => "Document properties",
            Self::HiddenText => "Hidden text",
            Self::HeadersFootersWatermarks => "Headers, footers & watermark",
            Self::Notes => "Footnotes & endnotes",
            Self::Conflicts => "Unresolved merge conflicts",
            Self::Bookmarks => "Bookmarks",
        }
    }
}

/// One inspector finding for a non-empty category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorFinding {
    pub category: InspectorCategory,
    pub count: usize,
    pub summary: String,
}

/// Scans `doc` and returns findings for all categories that have items present.
pub fn inspect(doc: &TextDoc) -> Vec<InspectorFinding> {
    let mut out = Vec::new();
    let comment_n = doc.live_comments().len();
    if comment_n > 0 {
        out.push(InspectorFinding {
            category: InspectorCategory::Comments,
            count: comment_n,
            summary: format!("{comment_n} comment(s)"),
        });
    }
    let change_n = doc.scoped_edits().len();
    if change_n > 0 || doc.tracking {
        out.push(InspectorFinding {
            category: InspectorCategory::TrackedChanges,
            count: change_n.max(usize::from(doc.tracking)),
            summary: if change_n > 0 {
                format!("{change_n} pending revision edit(s)")
            } else {
                "Track Changes enabled".into()
            },
        });
    }
    if !doc.props.is_empty() {
        out.push(InspectorFinding {
            category: InspectorCategory::DocProperties,
            count: 1,
            summary: "Title/author/metadata/protection fields set".into(),
        });
    }
    let hidden_spans = count_hidden_spans(doc);
    if hidden_spans > 0 {
        out.push(InspectorFinding {
            category: InspectorCategory::HiddenText,
            count: hidden_spans,
            summary: format!("{hidden_spans} hidden text span(s)"),
        });
    }
    let hf_count = usize::from(doc.header.is_some())
        + usize::from(doc.footer.is_some())
        + usize::from(doc.first_page.is_some())
        + usize::from(doc.even_pages.is_some())
        + usize::from(doc.settings.watermark.is_some());
    if hf_count > 0 {
        out.push(InspectorFinding {
            category: InspectorCategory::HeadersFootersWatermarks,
            count: hf_count,
            summary: format!("{hf_count} header/footer/watermark element(s)"),
        });
    }
    let note_n = doc.note_numbers().len();
    if note_n > 0 {
        out.push(InspectorFinding {
            category: InspectorCategory::Notes,
            count: note_n,
            summary: format!("{note_n} footnote/endnote(s)"),
        });
    }
    let conf_n = doc.live_conflicts().len();
    if conf_n > 0 {
        out.push(InspectorFinding {
            category: InspectorCategory::Conflicts,
            count: conf_n,
            summary: format!("{conf_n} unresolved merge conflict(s)"),
        });
    }
    let bm_n = doc.live_bookmarks().len();
    if bm_n > 0 {
        out.push(InspectorFinding {
            category: InspectorCategory::Bookmarks,
            count: bm_n,
            summary: format!("{bm_n} bookmark(s)"),
        });
    }
    out
}

fn count_hidden_spans(doc: &TextDoc) -> usize {
    let mut n = 0;
    for b in doc.blocks.iter() {
        if let Some(p) = b.as_para() {
            for (s, e, a) in p.spans() {
                if s < e && doc.attrs.get(a).hidden == Some(true) {
                    n += 1;
                }
            }
        }
    }
    n
}

fn push_apply(work: &mut TextDoc, ops: &mut Vec<TextOp>, op: TextOp) {
    use officina_core::history::Op;
    let applied = op.clone().apply(work);
    if !matches!(applied, TextOp::Nop) {
        ops.push(op);
    }
}

/// Builds undoable ops removing all items in `cats` from `doc`.
pub fn remove_categories_ops(doc: &mut TextDoc, cats: &[InspectorCategory]) -> Vec<TextOp> {
    let mut work = doc.clone();
    let mut ops = Vec::new();

    for &cat in cats {
        match cat {
            InspectorCategory::Comments => {
                // Remove comment marks from body spans (reverse order), then clear comments store.
                for bi in (0..work.blocks.len()).rev() {
                    let Some(p) = work.para(bi).cloned() else { continue };
                    let spans: Vec<_> = p.spans().collect();
                    for (s, e, a) in spans.into_iter().rev() {
                        if s < e && work.attrs.get(a).comments.is_some() {
                            let mut na = work.attrs.get(a).clone();
                            na.comments = None;
                            let id = work.attrs.intern(na);
                            push_apply(&mut work, &mut ops, TextOp::Restyle { block: bi as u32, start: s, end: e, runs: vec![(s, id)] });
                        }
                    }
                }
                let ids: Vec<_> = work.comments.iter().map(|(id, _)| id).collect();
                for id in ids {
                    push_apply(&mut work, &mut ops, TextOp::SetComment { id, comment: None });
                }
            }
            InspectorCategory::TrackedChanges => {
                let res_ops = work.resolve_ops(Resolve::Accept, |_| true);
                for op in res_ops {
                    push_apply(&mut work, &mut ops, op);
                }
                if work.tracking {
                    push_apply(&mut work, &mut ops, TextOp::SetTracking { on: false });
                }
                let rev_ids: Vec<_> = work.revisions.iter().map(|(id, _)| id).collect();
                for id in rev_ids {
                    push_apply(&mut work, &mut ops, TextOp::SetRevision { id, rev: None });
                }
            }
            InspectorCategory::DocProperties => {
                if !work.props.is_empty() {
                    push_apply(&mut work, &mut ops, TextOp::SetProperties { props: DocProps::default() });
                }
            }
            InspectorCategory::HiddenText => {
                for bi in (0..work.blocks.len()).rev() {
                    let Some(p) = work.para(bi).cloned() else { continue };
                    let spans: Vec<_> = p.spans().collect();
                    for (s, e, a) in spans.into_iter().rev() {
                        if s < e && work.attrs.get(a).hidden == Some(true) {
                            push_apply(&mut work, &mut ops, TextOp::Splice { block: bi as u32, at: s, del: e - s, ins: Fragment::default() });
                        }
                    }
                }
            }
            InspectorCategory::HeadersFootersWatermarks => {
                if work.header.is_some() || work.footer.is_some() || work.first_page.is_some() || work.even_pages.is_some() {
                    push_apply(&mut work, &mut ops, TextOp::SetMargins { header: None, footer: None, first_page: None, even_pages: None });
                }
                if work.settings.watermark.is_some() {
                    let mut st = work.settings.clone();
                    st.watermark = None;
                    push_apply(&mut work, &mut ops, TextOp::SetSettings { settings: st });
                }
            }
            InspectorCategory::Notes => {
                for bi in (0..work.blocks.len()).rev() {
                    let Some(p) = work.para(bi).cloned() else { continue };
                    if !p.text.contains(OBJECT_CHAR) {
                        continue;
                    }
                    let spans: Vec<_> = p.spans().collect();
                    for (s, e, a) in spans.into_iter().rev() {
                        if s < e && work.attrs.get(a).note.is_some() {
                            push_apply(&mut work, &mut ops, TextOp::Splice { block: bi as u32, at: s, del: e - s, ins: Fragment::default() });
                        }
                    }
                }
                let ids: Vec<_> = work.notes.iter().map(|(id, _)| id).collect();
                for id in ids {
                    push_apply(&mut work, &mut ops, TextOp::SetNote { id, note: None });
                }
            }
            InspectorCategory::Conflicts => {
                let ids: Vec<_> = work.conflicts().into_iter().map(|c| c.id).collect();
                for id in ids {
                    let take_ops = work.take_ops(id, crate::merge::Take::Mine);
                    for op in take_ops {
                        push_apply(&mut work, &mut ops, op);
                    }
                }
            }
            InspectorCategory::Bookmarks => {
                let names: Vec<_> = work.bookmarks.keys().cloned().collect();
                for name in names {
                    push_apply(&mut work, &mut ops, TextOp::SetBookmark { name, bookmark: None });
                }
            }
        }
    }
    doc.attrs = work.attrs;
    ops
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CharAttrs, Comment, Revision};
    use officina_core::history::{History, Op};

    #[test]
    fn inspector_finds_and_removes_categories_as_one_undoable_step() {
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        let mut props = DocProps::default();
        props.title = "Secret Plan".into();
        props.author = "Alice".into();
        TextOp::SetProperties { props }.apply(&mut d);

        let rev = d.revisions.next_id();
        TextOp::SetRevision {
            id: rev,
            rev: Some(Revision { set: 0, author: "Alice".into(), date: "2026-11-30".into(), name: "Draft".into() }),
        }
        .apply(&mut d);
        let cid = d.comments.next_id();
        TextOp::SetComment {
            id: cid,
            comment: Some(Comment { author: "Alice".into(), initials: "A".into(), date: "2026-11-30".into(), text: "Fix this".into(), parent: None, done: false }),
        }
        .apply(&mut d);
        let hid = d.attrs.intern(CharAttrs { hidden: Some(true), ..Default::default() });
        let ins_c = d.attrs.intern(CharAttrs { rev: Some(rev), comments: Some([cid][..].into()), ..Default::default() });
        d.push_para("Visible secret draft", 0, vec![(0, 0), (8, hid), (15, ins_c)]);
        TextOp::SetMargins {
            header: Some(crate::model::HeaderFooter { text: "Confidential".into(), align: crate::model::Align::Center, paras: vec![] }),
            footer: None,
            first_page: None,
            even_pages: None,
        }
        .apply(&mut d);
        TextOp::SetBookmark { name: "mark1".into(), bookmark: Some(crate::model::Bookmark { block: d.para(0).unwrap().id, offset: 0 }) }.apply(&mut d);

        let findings = inspect(&d);
        assert!(findings.len() >= 5, "{findings:?}");

        let cats: Vec<_> = findings.iter().map(|f| f.category).collect();
        let ops = remove_categories_ops(&mut d, &cats);
        let mut h = History::new();
        h.run(&mut d, "Remove Inspected Items", ops);
        assert!(inspect(&d).is_empty(), "remaining: {:?}", inspect(&d));
        assert_eq!(d.plain_text(), "Visible draft");

        h.undo(&mut d);
        assert!(!inspect(&d).is_empty());
        assert_eq!(d.props.title, "Secret Plan");
        assert_eq!(d.plain_text(), "Visible secret draft");
    }
}
