//! The Slides real-deck sweep (docs/spec/officina.md §9.2, §16.36, §16.169):
//! every `.pptx`, `.pptm`, `.ppsx`, `.potx`, `.odp`, `.ppt`, `.pps`, and `.pot`
//! under the given directories is read by our reader (with bounded reads and
//! timeouts), written through both `.pptx` and `.odp`, and read back.
//!
//!   cargo run --release --example corpus_slides -- [--adversarial] SRC[=LO] [SRC[=LO] ...]
//!
//! `LO` holds LibreOffice's `.odp` of each file, made beforehand with
//! `soffice --headless --convert-to odp --outdir LO SRC/*.pptx`; without it
//! only our reading and round trips are checked. Any panic or timeout fails
//! the gate. The corpus is test data and stays out of the repository.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use officina_convert::xml::{self, El};
use officina_convert::zip::{Archive, ZipWriter};
use officina_convert::{odp, ppt, pptx};
use officina_slides::model::{Deck, Shape, ShapeKind};

/// Maximum input file size read per deck (128 MiB).
const MAX_FILE_BYTES: u64 = 128 << 20;
/// Maximum output buffer size when round-tripping a deck (256 MiB).
const MAX_OUT_BYTES: usize = 256 << 20;
/// Maximum text buffer compared per deck (4 MiB).
const MAX_TEXT_BYTES: usize = 4 << 20;
/// Maximum time allowed per file (read + both round trips).
const LIMIT: Duration = Duration::from_secs(120);

/// A bounded in-memory writer that refuses to grow past `MAX_OUT_BYTES`.
struct BoundedWriter {
    buf: Vec<u8>,
    max: usize,
}

impl BoundedWriter {
    fn new(max: usize) -> Self {
        Self { buf: Vec::new(), max }
    }
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.max {
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, "output buffer limit exceeded"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("open failed: {e}"))?;
    if let Ok(m) = f.metadata() {
        if m.len() > max {
            return Err(format!("file exceeds {} MiB limit ({} bytes)", max >> 20, m.len()));
        }
    }
    let mut buf = Vec::new();
    f.take(max + 1).read_to_end(&mut buf).map_err(|e| format!("read failed: {e}"))?;
    if buf.len() as u64 > max {
        return Err(format!("file exceeds {} MiB limit", max >> 20));
    }
    Ok(buf)
}

fn push_limited(out: &mut String, s: &str) {
    if out.len() >= MAX_TEXT_BYTES {
        return;
    }
    let left = MAX_TEXT_BYTES - out.len();
    if s.len() <= left {
        out.push_str(s);
    } else {
        let mut end = left;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
}

fn words(t: &str) -> HashMap<String, usize> {
    let mut m = HashMap::new();
    for w in t.split(|c: char| c.is_whitespace() || c == '\u{2028}') {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric());
        if w.is_empty() || w.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        *m.entry(w.to_string()).or_default() += 1;
    }
    m
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Counts {
    slides: usize,
    shapes: usize,
    top_shapes: usize,
    pictures: usize,
    videos: usize,
    groups: usize,
    notes: usize,
    hidden: usize,
    transitions: usize,
    builds: usize,
    words_total: usize,
}

fn count_shapes(shapes: &[Shape], c: &mut Counts, text: &mut String, depth: usize) {
    if depth > 64 {
        return;
    }
    for s in shapes {
        c.shapes += 1;
        if let Some(t) = s.text() {
            push_limited(text, &t.text());
            push_limited(text, "\n");
        }
        match &s.kind {
            ShapeKind::Picture { .. } => c.pictures += 1,
            ShapeKind::Video { .. } => c.videos += 1,
            ShapeKind::Group { shapes, .. } => {
                c.groups += 1;
                count_shapes(shapes, c, text, depth + 1);
            }
            ShapeKind::Geom { .. } | ShapeKind::Diagram { .. } => {}
        }
    }
}

/// Metrics and slide text (not layouts, masters or notes).
fn deck_metrics(d: &mut Deck) -> (Counts, String) {
    let mut c = Counts { slides: d.slide_count(), ..Counts::default() };
    let mut text = String::new();
    for i in 0..d.slide_count() {
        if let Ok(s) = d.slide(i) {
            c.top_shapes += s.shapes.len();
            if s.notes.as_ref().is_some_and(|n| !n.text().trim().is_empty()) {
                c.notes += 1;
            }
            if s.hidden {
                c.hidden += 1;
            }
            if s.transition.is_some() {
                c.transitions += 1;
            }
            c.builds += s.builds.len();
            count_shapes(&s.shapes, &mut c, &mut text, 0);
        }
    }
    c.words_total = words(&text).values().sum();
    (c, text)
}

/// LibreOffice's `.odp`: its page count and the pages' text (notes left out).
fn lo_odp(path: &Path) -> Option<(usize, String)> {
    let data = read_bounded(path, MAX_FILE_BYTES).ok()?;
    let a = Archive::open(&data).ok()?;
    let e = a.find("content.xml")?;
    if e.size > MAX_FILE_BYTES {
        return None;
    }
    let content = xml::parse(&a.read(e).ok()?).ok()?;
    let pres = content.find("office:presentation")?;
    let mut text = String::new();
    fn walk(e: &El, out: &mut String, depth: usize) {
        if depth > 128 || out.len() >= MAX_TEXT_BYTES {
            return;
        }
        for k in e.els() {
            if k.name == "presentation:notes" {
                continue;
            }
            if k.name == "text:p" || k.name == "text:h" {
                odf_text(k, out, 0);
                push_limited(out, "\n");
            } else {
                walk(k, out, depth + 1);
            }
        }
    }
    let pages: Vec<&El> = pres.children("draw:page").collect();
    for p in &pages {
        walk(p, &mut text, 0);
    }
    Some((pages.len(), text))
}

/// An ODF paragraph's text: `text:s` spaces, tabs and line breaks as text.
fn odf_text(e: &El, out: &mut String, depth: usize) {
    if depth > 64 || out.len() >= MAX_TEXT_BYTES {
        return;
    }
    for k in &e.kids {
        match k {
            xml::Node::Text(t) => push_limited(out, t),
            xml::Node::El(c) => match c.name.as_str() {
                "text:s" => {
                    let n = c.attr("text:c").and_then(|v| v.parse().ok()).unwrap_or(1usize).min(1000);
                    push_limited(out, &" ".repeat(n));
                }
                "text:tab" => push_limited(out, "\t"),
                "text:line-break" => push_limited(out, "\n"),
                _ => odf_text(c, out, depth + 1),
            },
        }
    }
}

fn is_slides_ext(ext: &str) -> bool {
    matches!(ext, "pptx" | "pptm" | "ppsx" | "potx" | "odp" | "ppt" | "pps" | "pot")
}

fn collect_dir(dir: &Path, lo: Option<&Path>, out: &mut Vec<(PathBuf, Option<PathBuf>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_dir(&p, lo, out);
        } else {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if is_slides_ext(&ext) {
                let lo_file = lo.and_then(|l| p.file_name().map(|f| l.join(Path::new(f).with_extension("odp"))));
                out.push((p, lo_file));
            }
        }
    }
}

#[derive(Default)]
struct RtStats {
    slide_same: usize,
    shape_same: usize,
    word_same: usize,
    exact_same: usize,
}

#[derive(Debug)]
struct FileOutcome {
    kind: &'static str,
    ms: f64,
    status: Status,
}

#[derive(Debug)]
enum Status {
    Refused(String),
    Panic(String),
    Read {
        notes: Vec<String>,
        pptx: RtOutcome,
        odp: RtOutcome,
        lo: Option<(usize, usize, usize, usize)>,
    },
}

#[derive(Debug)]
enum RtOutcome {
    Same,
    Diff {
        base: Counts,
        back: Counts,
        words_same: bool,
    },
    Err(String),
    Panic,
}

fn round_trip(deck: &mut Deck, base_counts: &Counts, base_words: &HashMap<String, usize>, to_odp: bool) -> RtOutcome {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut bw = BoundedWriter::new(MAX_OUT_BYTES);
        let w = if to_odp { odp::write(deck, &mut bw) } else { pptx::write(deck, &mut bw) };
        if let Err(e) = w {
            return Err(format!("write failed: {e}"));
        }
        let read = if to_odp {
            odp::read(&bw.buf).map_err(|e| e.to_string())
        } else {
            pptx::read(&bw.buf).map_err(|e| e.to_string())
        };
        match read {
            Ok((mut d, _)) => Ok(deck_metrics(&mut d)),
            Err(e) => Err(format!("read back failed: {e}")),
        }
    }));
    match res {
        Err(_) => RtOutcome::Panic,
        Ok(Err(e)) => RtOutcome::Err(e),
        Ok(Ok((c, t))) => {
            let w_same = words(&t) == *base_words;
            if c.slides == base_counts.slides
                && c.shapes == base_counts.shapes
                && c.pictures == base_counts.pictures
                && c.videos == base_counts.videos
                && c.groups == base_counts.groups
                && c.notes == base_counts.notes
                && c.hidden == base_counts.hidden
                && c.transitions == base_counts.transitions
                && c.builds == base_counts.builds
                && w_same
            {
                RtOutcome::Same
            } else {
                RtOutcome::Diff { base: base_counts.clone(), back: c, words_same: w_same }
            }
        }
    }
}

fn process_bytes(ext: &str, data: &[u8], lo: Option<&Path>) -> FileOutcome {
    let kind = match ext {
        "odp" => "odp",
        "ppt" | "pps" | "pot" => "ppt",
        _ => "pptx",
    };
    let t = Instant::now();
    let got = std::panic::catch_unwind(|| match kind {
        "odp" => odp::read(data).map_err(|e| e.to_string()),
        "ppt" => ppt::read(data, None).map_err(|e| e.to_string()),
        _ => pptx::read(data).map_err(|e| e.to_string()),
    });
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let (mut deck, loaded) = match got {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return FileOutcome { kind, ms, status: Status::Refused(e) },
        Err(_) => return FileOutcome { kind, ms, status: Status::Panic("read panicked".into()) },
    };
    let notes = loaded.report.lines();
    let (counts, ours) = deck_metrics(&mut deck);
    let base_words = words(&ours);
    let pptx_rt = round_trip(&mut deck, &counts, &base_words, false);
    let odp_rt = round_trip(&mut deck, &counts, &base_words, true);
    let lo = lo.and_then(lo_odp).map(|(pages, lot)| {
        let b = words(&lot);
        let total: usize = b.values().sum();
        let got: usize = b.iter().map(|(w, n)| (*n).min(*base_words.get(w).unwrap_or(&0))).sum();
        (pages, counts.slides, got, total)
    });
    FileOutcome {
        kind,
        ms,
        status: Status::Read { notes, pptx: pptx_rt, odp: odp_rt, lo },
    }
}

fn adversarial_cases() -> Vec<(String, &'static str, Vec<u8>)> {
    let mut out = Vec::new();
    // 1. Empty and garbage bytes for all 3 formats.
    for ext in ["pptx", "odp", "ppt"] {
        out.push((format!("adv:empty.{ext}"), ext, Vec::new()));
        out.push((format!("adv:garbage.{ext}"), ext, vec![0xFF, 0x00, 0xFE, 0x13, 0x37, 0x99]));
    }
    // 2. Truncated valid PPTX / ODP / PPT packages.
    let mut deck = Deck::new();
    let p_bytes = pptx::write(&mut deck, Vec::new()).unwrap_or_default();
    let o_bytes = odp::write(&mut deck, Vec::new()).unwrap_or_default();
    let b_bytes = ppt::sample::deck(None);
    for (label, ext, bytes) in [("pptx", "pptx", &p_bytes), ("odp", "odp", &o_bytes), ("ppt", "ppt", &b_bytes)] {
        if bytes.len() > 64 {
            out.push((format!("adv:trunc-half.{label}"), ext, bytes[..bytes.len() / 2].to_vec()));
            out.push((format!("adv:trunc-64.{label}"), ext, bytes[..64].to_vec()));
        }
    }
    // 3. Zip bomb / huge declared uncompressed XML entry.
    {
        let mut z = ZipWriter::new(Vec::new());
        let huge = vec![b' '; 8 << 20];
        let _ = z.add("[Content_Types].xml", b"<Types/>");
        let _ = z.add("_rels/.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#);
        let _ = z.add("ppt/presentation.xml", &huge);
        if let Ok(b) = z.finish() {
            out.push(("adv:blank-8m-pres.pptx".into(), "pptx", b));
        }
    }
    // 4. Deeply nested groups + huge table span/repeat + NaN/Inf in ODP.
    {
        let mut z = ZipWriter::new(Vec::new());
        let _ = z.add("mimetype", b"application/vnd.oasis.opendocument.presentation");
        let _ = z.add("styles.xml", br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"><office:master-styles><style:master-page style:name="Default" style:page-layout-name="PM1"/></office:master-styles></office:document-styles>"#);
        let mut content = String::from(r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"><office:body><office:presentation><draw:page draw:name="p1" draw:master-page-name="Default">"#);
        for _ in 0..80 {
            content.push_str("<draw:g>");
        }
        content.push_str(r#"<draw:frame svg:x="NaNcm" svg:y="-1e9cm" svg:width="1e9cm" svg:height="1e9cm"><table:table><table:table-column table:number-columns-repeated="999999999"/><table:table-row><table:table-cell table:number-columns-spanned="999999" table:number-rows-spanned="999999" table:number-columns-repeated="999999"><text:p>bomb</text:p></table:table-cell></table:table-row></table:table></draw:frame>"#);
        for _ in 0..80 {
            content.push_str("</draw:g>");
        }
        content.push_str("</draw:page></office:presentation></office:body></office:document-content>");
        let _ = z.add("content.xml", content.as_bytes());
        if let Ok(b) = z.finish() {
            out.push(("adv:deep-group-table.odp".into(), "odp", b));
        }
    }
    // 5. Invalid UTF-8 XML and deep PPTX grpSp.
    {
        let mut z = ZipWriter::new(Vec::new());
        let _ = z.add("_rels/.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/></Relationships>"#);
        let _ = z.add("ppt/presentation.xml", b"\xFF\xFE<p:presentation/>");
        if let Ok(b) = z.finish() {
            out.push(("adv:invalid-utf8.pptx".into(), "pptx", b));
        }
    }
    // 6. Encrypted PPT without password + mutated PPT records.
    out.push(("adv:encrypted-no-pw.ppt".into(), "ppt", ppt::sample::deck(Some("secret"))));
    let mut mut_ppt = b_bytes;
    for i in (512..mut_ppt.len()).step_by(97) {
        mut_ppt[i] ^= 0xA5;
    }
    out.push(("adv:corrupt-records.ppt".into(), "ppt", mut_ppt));
    out
}

enum Input {
    File(PathBuf, Option<PathBuf>),
    Memory(String, &'static str, Vec<u8>),
}

fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    let mut inputs: Vec<Input> = Vec::new();
    let mut run_adv = false;
    for a in std::env::args().skip(1) {
        if a == "--adversarial" {
            run_adv = true;
            continue;
        }
        let (src, lo) = match a.split_once('=') {
            Some((s, l)) => (PathBuf::from(s), Some(PathBuf::from(l))),
            None => (PathBuf::from(&a), None),
        };
        if src.is_file() {
            let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if is_slides_ext(&ext) {
                let lo_file = lo.and_then(|l| src.file_name().map(|f| l.join(Path::new(f).with_extension("odp"))));
                inputs.push(Input::File(src, lo_file));
            }
        } else {
            let mut v = Vec::new();
            collect_dir(&src, lo.as_deref(), &mut v);
            for (f, l) in v {
                inputs.push(Input::File(f, l));
            }
        }
    }
    if run_adv {
        for (name, ext, data) in adversarial_cases() {
            inputs.push(Input::Memory(name, ext, data));
        }
    }

    let (mut total, mut read, mut refused, mut panics, mut timeouts) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut pptx_rt = RtStats::default();
    let mut odp_rt = RtStats::default();
    let (mut slides_same, mut slides_compared) = (0usize, 0usize);
    let (mut have, mut want) = (0usize, 0usize);
    let mut notes: BTreeMap<(String, String), (usize, u64)> = BTreeMap::new();
    let mut slowest = (0.0f64, String::new());
    let mut by_kind: BTreeMap<&'static str, (usize, usize, usize)> = BTreeMap::new();

    for item in inputs {
        total += 1;
        let (name, ext, data, lo) = match item {
            Input::File(p, l) => {
                let name = p.display().to_string();
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                match read_bounded(&p, MAX_FILE_BYTES) {
                    Ok(d) => (name, ext, d, l),
                    Err(e) => {
                        refused += 1;
                        println!("refused\t{name}\t{e}");
                        continue;
                    }
                }
            }
            Input::Memory(name, ext, data) => (name, ext.to_string(), data, None),
        };
        let (tx, rx) = mpsc::channel();
        let ext_c = ext.clone();
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || {
                let r = std::panic::catch_unwind(|| process_bytes(&ext_c, &data, lo.as_deref())).unwrap_or_else(|_| FileOutcome {
                    kind: "unknown",
                    ms: 0.0,
                    status: Status::Panic("thread panicked".into()),
                });
                let _ = tx.send(r);
            })
            .expect("spawn");
        let outcome = match rx.recv_timeout(LIMIT) {
            Ok(o) => o,
            Err(_) => {
                timeouts += 1;
                println!("TIMEOUT\t{name}");
                continue;
            }
        };
        if outcome.ms > slowest.0 {
            slowest = (outcome.ms, name.clone());
        }
        let ke = by_kind.entry(outcome.kind).or_default();
        ke.0 += 1;
        match outcome.status {
            Status::Refused(e) => {
                refused += 1;
                ke.2 += 1;
                println!("refused\t{name}\t{e}");
            }
            Status::Panic(e) => {
                panics += 1;
                println!("PANIC\t{name}\t{e}");
            }
            Status::Read { notes: file_notes, pptx: prt, odp: ort, lo } => {
                read += 1;
                ke.1 += 1;
                for l in file_notes {
                    let mut it = l.splitn(4, '\t');
                    let (k, n, w) = (it.next().unwrap_or(""), it.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(1), it.next().unwrap_or(""));
                    let e = notes.entry((k.to_string(), w.to_string())).or_default();
                    e.0 += 1;
                    e.1 += n;
                }
                for (label, rt, stats) in [("pptx", &prt, &mut pptx_rt), ("odp", &ort, &mut odp_rt)] {
                    match rt {
                        RtOutcome::Same => {
                            stats.slide_same += 1;
                            stats.shape_same += 1;
                            stats.word_same += 1;
                            stats.exact_same += 1;
                        }
                        RtOutcome::Diff { base, back, words_same } => {
                            if base.slides == back.slides {
                                stats.slide_same += 1;
                            }
                            if base.shapes == back.shapes {
                                stats.shape_same += 1;
                            }
                            if *words_same {
                                stats.word_same += 1;
                            }
                            let mut diffs = Vec::new();
                            if base.slides != back.slides {
                                diffs.push(format!("slides {}->{}", base.slides, back.slides));
                            }
                            if base.shapes != back.shapes {
                                diffs.push(format!("shapes {}->{}", base.shapes, back.shapes));
                            }
                            if base.pictures != back.pictures {
                                diffs.push(format!("pics {}->{}", base.pictures, back.pictures));
                            }
                            if base.videos != back.videos {
                                diffs.push(format!("vids {}->{}", base.videos, back.videos));
                            }
                            if base.groups != back.groups {
                                diffs.push(format!("groups {}->{}", base.groups, back.groups));
                            }
                            if base.notes != back.notes {
                                diffs.push(format!("notes {}->{}", base.notes, back.notes));
                            }
                            if base.hidden != back.hidden {
                                diffs.push(format!("hidden {}->{}", base.hidden, back.hidden));
                            }
                            if base.transitions != back.transitions {
                                diffs.push(format!("trans {}->{}", base.transitions, back.transitions));
                            }
                            if base.builds != back.builds {
                                diffs.push(format!("builds {}->{}", base.builds, back.builds));
                            }
                            if !*words_same {
                                diffs.push(format!("words {}->{}", base.words_total, back.words_total));
                            }
                            println!("{label}_diff\t{name}\t{}", diffs.join(", "));
                        }
                        RtOutcome::Err(e) => println!("{label}_err\t{name}\t{e}"),
                        RtOutcome::Panic => {
                            panics += 1;
                            println!("{label}_PANIC\t{name}");
                        }
                    }
                }
                if let Some((pages, ours_slides, got, tot)) = lo {
                    slides_compared += 1;
                    if pages == ours_slides {
                        slides_same += 1;
                    } else {
                        println!("lo_slides_diff\t{name}\tours {ours_slides} LO {pages}");
                    }
                    have += got;
                    want += tot;
                }
            }
        }
    }

    let mut nv: Vec<_> = notes.into_iter().collect();
    nv.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    eprintln!("fidelity notes, by files:");
    for ((k, w), (f, n)) in nv.iter().take(40) {
        eprintln!("note\t{f} files ({n}x)\t{k}\t{w}");
    }
    println!(
        "files {total}  read {read}  refused {refused}  panics {panics}  timeouts {timeouts}"
    );
    for (k, (tot, rd, rf)) in by_kind {
        println!("  format {k}: total {tot}  read {rd}  refused {rf}");
    }
    println!(
        "pptx round-trip: exact {}/{read}  slides {}/{read}  shapes {}/{read}  words {}/{read}",
        pptx_rt.exact_same, pptx_rt.slide_same, pptx_rt.shape_same, pptx_rt.word_same
    );
    println!(
        "odp  round-trip: exact {}/{read}  slides {}/{read}  shapes {}/{read}  words {}/{read}",
        odp_rt.exact_same, odp_rt.slide_same, odp_rt.shape_same, odp_rt.word_same
    );
    if slides_compared > 0 {
        println!(
            "LO slide parity {slides_same}/{slides_compared}; words {:.2} % ({have}/{want})",
            100.0 * have as f64 / want.max(1) as f64
        );
    }
    println!("slowest {:.0} ms {}", slowest.0, slowest.1);
    if panics > 0 || timeouts > 0 {
        std::process::exit(1);
    }
}
