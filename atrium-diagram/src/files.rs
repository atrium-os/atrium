//! File format detection, native `.odiagram`/`.ostencil` codec, `sealed`
//! encryption, jailed foreign-format import via `officina-convert`, and
//! in-process writers (`docs/spec/officina-diagram.md` §4, §7.2).

use std::io;
use std::path::PathBuf;
use std::sync::mpsc;

use officina_convert::crypt::CryptError;
use officina_convert::drawio;
use officina_convert::excalidraw;
use officina_convert::launch::ConvertError;
use officina_convert::odg;
use officina_convert::sealed::{self, Protection};
use officina_convert::shape_data;
use officina_convert::vsdx::{self, VsdxKind};
use officina_diagram::code_export::{
    export_d2, export_page_dot, export_page_mermaid, export_plantuml,
};
use officina_diagram::draw::DrawOptions;
use officina_diagram::masters::{diagram_to_stencil, extract_document_stencil};
use officina_diagram::model::{Diagram, Page, Stencil};
use officina_diagram::{native, png, stencils, svg};
use officina_text::layout::{Fonts, PinnedFonts};

use crate::doc::Doc;
use crate::print::{self, PrintConfig};

/// Supported diagram, stencil, and export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Native,
    Stencil,
    Vsdx,
    Vssx,
    Vstx,
    Vsdm,
    Vssm,
    Vstm,
    Vsd,
    Vdx,
    Odg,
    Drawio,
    Excalidraw,
    Mermaid,
    Dot,
    PlantUml,
    D2,
    Svg,
    Pdf,
    Png,
    PngHighDpi,
    Csv,
    Json,
    Other,
}

/// Identifies a file format from its filename extension.
pub fn format_of(name: &str) -> Format {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".odiagram") {
        Format::Native
    } else if lower.ends_with(".ostencil") {
        Format::Stencil
    } else if lower.ends_with(".vsdx") {
        Format::Vsdx
    } else if lower.ends_with(".vssx") {
        Format::Vssx
    } else if lower.ends_with(".vstx") {
        Format::Vstx
    } else if lower.ends_with(".vsdm") {
        Format::Vsdm
    } else if lower.ends_with(".vssm") {
        Format::Vssm
    } else if lower.ends_with(".vstm") {
        Format::Vstm
    } else if lower.ends_with(".vsd") {
        Format::Vsd
    } else if lower.ends_with(".vdx") {
        Format::Vdx
    } else if lower.ends_with(".odg") {
        Format::Odg
    } else if lower.ends_with(".drawio") {
        Format::Drawio
    } else if lower.ends_with(".excalidraw") {
        Format::Excalidraw
    } else if lower.ends_with(".mmd") {
        Format::Mermaid
    } else if lower.ends_with(".dot") {
        Format::Dot
    } else if lower.ends_with(".puml") || lower.ends_with(".plantuml") {
        Format::PlantUml
    } else if lower.ends_with(".d2") {
        Format::D2
    } else if lower.ends_with(".svg") {
        Format::Svg
    } else if lower.ends_with(".pdf") {
        Format::Pdf
    } else if lower.ends_with(".png") {
        Format::Png
    } else if lower.ends_with(".csv") {
        Format::Csv
    } else if lower.ends_with(".json") {
        Format::Json
    } else {
        Format::Other
    }
}

pub fn is_native(name: &str) -> bool {
    format_of(name) == Format::Native
}

/// Templates open as a new untitled diagram so Save routes to Save As.
pub fn is_template(name: &str) -> bool {
    matches!(format_of(name), Format::Vstx | Format::Vstm)
}

/// Read-only import formats (`.vsd`, `.vdx`, `.mmd`, `.dot`, `.puml`, `.d2`) never overwrite in place;
/// ordinary Save prompts Save As.
pub fn is_import_only(name: &str) -> bool {
    matches!(
        format_of(name),
        Format::Vsd
            | Format::Vdx
            | Format::Mermaid
            | Format::Dot
            | Format::PlantUml
            | Format::D2
    )
}

/// Returns the filename stem without its final extension.
pub fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

/// Runs the sandboxed `officina-convert` worker on `data`.
pub fn convert(kind: &str, data: &[u8], password: Option<&str>) -> Result<(Vec<u8>, Vec<String>), ConvertError> {
    officina_convert::launch::convert(kind, data, password)
}

/// Opens a diagram or stencil file from `data`, dispatching native files
/// directly in-process and foreign files exclusively to the jailed
/// `officina-convert` worker.
pub fn load_with(name: &str, data: &[u8], password: Option<&str>) -> Result<Doc, ConvertError> {
    let fmt = format_of(name);
    let failed = ConvertError::Failed;

    if fmt == Format::Native {
        if sealed::is_sealed(data) {
            let Some(pw) = password else {
                return Err(ConvertError::NeedsPassword);
            };
            let (plain, sealer) = sealed::unseal(data, pw).map_err(|e| match e {
                CryptError::WrongPassword => ConvertError::WrongPassword,
                other => failed(format!("“{name}” couldn't be opened: {other}")),
            })?;
            let mut d = Doc::from_native(name, &plain)
                .map_err(|e| failed(format!("“{name}” isn't a diagram this app can read: {e}")))?;
            d.protection = Some(Protection {
                password: pw.to_string(),
                sealer,
            });
            d.status = format!("Opened “{name}”, protected with a password.");
            return Ok(d);
        }
        let mut d = Doc::from_native(name, data)
            .map_err(|e| failed(format!("“{name}” isn't a diagram this app can read: {e}")))?;
        d.status = format!("Opened “{name}”.");
        return Ok(d);
    }

    if fmt == Format::Stencil {
        let stencil = load_stencil_bytes(name, data, password)?;
        let mut d = diagram_from_stencil(name, &stencil);
        d.status = format!("Opened stencil “{name}” ({} masters).", stencil.masters.len());
        return Ok(d);
    }

    let kind = match fmt {
        Format::Vsdx => Some("vsdx"),
        Format::Vssx => Some("vssx"),
        Format::Vstx => Some("vstx"),
        Format::Vsdm => Some("vsdm"),
        Format::Vssm => Some("vssm"),
        Format::Vstm => Some("vstm"),
        Format::Vsd => Some("vsd"),
        Format::Vdx => Some("vdx"),
        Format::Odg => Some("odg"),
        Format::Drawio => Some("drawio"),
        Format::Excalidraw => Some("excalidraw"),
        Format::Mermaid => Some("mmd"),
        Format::Dot => Some("dot"),
        Format::PlantUml => Some("puml"),
        Format::D2 => Some("d2"),
        Format::Svg => Some("svg"),
        _ => None,
    };

    let Some(kind) = kind else {
        return Err(failed(format!("“{name}” is not a supported diagram format.")));
    };

    let (converted, notes) = convert(kind, data, password).map_err(|e| match e {
        ConvertError::Failed(w) => failed(format!("“{name}” couldn't be opened: {w}")),
        other => other,
    })?;

    let mut d = if matches!(fmt, Format::Vssx | Format::Vssm) {
        let stencil = native::read_stencil(&converted)
            .map_err(|e| failed(format!("“{name}”: converter stencil output didn't load: {e}")))?;
        diagram_from_stencil(name, &stencil)
    } else {
        Doc::from_native(name, &converted)
            .map_err(|e| failed(format!("“{name}”: converter output didn't load: {e}")))?
    };

    if let Some(pw) = password {
        d.protection = Some(Protection::new(pw));
    }
    if matches!(fmt, Format::Vsdm | Format::Vssm | Format::Vstm) {
        d.has_inert_macros = true;
    }
    if d.has_inert_macros
        && !notes.iter().any(|n| n.to_ascii_lowercase().contains("macro"))
    {
        d.notes.push(
            "Macros in this file are kept inert and never executed; Save As .vsdx or .odiagram to strip them."
                .into(),
        );
    }
    d.notes.extend(notes);

    if is_template(name) {
        d.name = format!("{}.odiagram", stem_of(name));
        d.dirty = true;
        d.status = format!("New diagram from template “{name}”. Save will choose a new location.");
    } else {
        d.status = match d.notes.len() {
            0 => format!("Opened “{name}”."),
            1 => format!("Opened “{name}”. {}", d.notes[0]),
            n => format!("Opened “{name}” with {n} import notes."),
        };
    }
    Ok(d)
}

/// Loads a standalone `.ostencil` (directly) or `.vssx`/`.vssm` (via jailed `officina-convert`).
pub fn load_stencil_bytes(
    name: &str,
    data: &[u8],
    password: Option<&str>,
) -> Result<Stencil, ConvertError> {
    let fmt = format_of(name);
    let failed = ConvertError::Failed;
    if fmt == Format::Stencil {
        let plain = if sealed::is_sealed(data) {
            let Some(pw) = password else {
                return Err(ConvertError::NeedsPassword);
            };
            let (p, _) = sealed::unseal(data, pw).map_err(|e| match e {
                CryptError::WrongPassword => ConvertError::WrongPassword,
                other => failed(format!("“{name}” couldn't be opened: {other}")),
            })?;
            p
        } else {
            data.to_vec()
        };
        return native::read_stencil(&plain)
            .map_err(|e| failed(format!("“{name}” isn't a valid stencil: {e}")));
    }
    let kind = match fmt {
        Format::Vssx => "vssx",
        Format::Vssm => "vssm",
        _ => return Err(failed(format!("“{name}” is not a stencil format."))),
    };
    let (converted, _notes) = convert(kind, data, password)?;
    native::read_stencil(&converted)
        .map_err(|e| failed(format!("“{name}”: converted stencil failed to load: {e}")))
}

fn diagram_from_stencil(name: &str, stencil: &Stencil) -> Doc {
    let mut diagram = Diagram::new();
    diagram.title = if stencil.name.is_empty() {
        stem_of(name).to_string()
    } else {
        stencil.name.clone()
    };
    diagram.theme = stencil.theme.clone();
    diagram.media = stencil.media.clone();
    let pid = diagram.pages.first().map_or(1, |p| p.id);
    if diagram.pages.is_empty() {
        diagram.pages.push(Page::new(pid, "Stencil Preview"));
    }
    // Lay out masters in a readable grid preview on Page-1.
    for (idx, m) in stencil.masters.iter().enumerate() {
        let col = (idx % 4) as f64;
        let row = (idx / 4) as f64;
        let px = 1.5 + col * 2.25;
        let py = (7.2 - row * 1.75).max(0.75);
        let _ = stencils::instantiate_master(&mut diagram, 0, m, px, py);
    }
    Doc::from_diagram(name, diagram)
}

/// Encodes `doc` into `format` in-process over our validated model.
pub fn encode(doc: &Doc, format: Format, fonts: &dyn Fonts) -> io::Result<Vec<u8>> {
    match format {
        Format::Native => doc.stored_native(),
        Format::Stencil => {
            let stencil_doc = extract_document_stencil(&doc.diagram, stem_of(&doc.name));
            let st = diagram_to_stencil(&stencil_doc);
            let raw = native::write_stencil(&st)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            match &doc.protection {
                Some(p) => Ok(p.sealer.seal(&raw)),
                None => Ok(raw),
            }
        }
        Format::Svg => {
            let opts = DrawOptions {
                for_print: true,
                include_background: true,
                page_fill: Some(officina_diagram::model::rgb(255, 255, 255)),
            };
            Ok(svg::write_page_svg(&doc.diagram, doc.page_idx, fonts, &opts).into_bytes())
        }
        Format::Png => encode_png_at_dpi(doc, 96.0, fonts),
        Format::PngHighDpi => encode_png_at_dpi(doc, 150.0, fonts),
        Format::Pdf => print::render_pdf(&doc.diagram, &PrintConfig::default(), fonts)
            .map_err(io::Error::other),
        Format::Vsdx | Format::Vstx | Format::Vsdm | Format::Vstm => {
            let kind = match format {
                Format::Vsdx => VsdxKind::Vsdx,
                Format::Vstx => VsdxKind::Vstx,
                Format::Vsdm => VsdxKind::Vsdm,
                Format::Vstm => VsdxKind::Vstm,
                _ => VsdxKind::Vsdx,
            };
            let raw = vsdx::write_kind(&doc.diagram, kind, Vec::new())?;
            match &doc.protection {
                Some(p) => officina_convert::launch::protect("vsdx", &raw, &p.password)
                    .map_err(|e| io::Error::other(e.to_string())),
                None => Ok(raw),
            }
        }
        Format::Vssx | Format::Vssm => {
            let raw = if format == Format::Vssm && !doc.diagram.opaque_parts.is_empty() {
                // Preserve inert VBA / opaque OPC parts byte-for-byte in macro-enabled stencils.
                let mut stencil_doc = doc.diagram.clone();
                stencil_doc.pages.clear();
                vsdx::write_kind(&stencil_doc, VsdxKind::Vssm, Vec::new())?
            } else {
                let kind = if format == Format::Vssm {
                    VsdxKind::Vssm
                } else {
                    VsdxKind::Vssx
                };
                let stencil_doc = extract_document_stencil(&doc.diagram, stem_of(&doc.name));
                let st = diagram_to_stencil(&stencil_doc);
                vsdx::write_stencil_kind(&st, kind, Vec::new())?
            };
            match &doc.protection {
                Some(p) => officina_convert::launch::protect("vsdx", &raw, &p.password)
                    .map_err(|e| io::Error::other(e.to_string())),
                None => Ok(raw),
            }
        }
        Format::Odg => {
            let raw = odg::write(&doc.diagram, Vec::new())?;
            match &doc.protection {
                Some(p) => officina_convert::launch::protect("odg", &raw, &p.password)
                    .map_err(|e| io::Error::other(e.to_string())),
                None => Ok(raw),
            }
        }
        Format::Drawio => drawio::write(&doc.diagram, Vec::new()),
        Format::Excalidraw => excalidraw::write::write(&doc.diagram).map_err(io::Error::other),
        Format::Mermaid => Ok(export_page_mermaid(&doc.diagram, doc.page_idx).into_bytes()),
        Format::Dot => Ok(export_page_dot(&doc.diagram, doc.page_idx).into_bytes()),
        Format::PlantUml => export_plantuml(&doc.diagram, doc.page_idx)
            .map(String::into_bytes)
            .map_err(io::Error::other),
        Format::D2 => export_d2(&doc.diagram, doc.page_idx)
            .map(String::into_bytes)
            .map_err(io::Error::other),
        Format::Csv => Ok(shape_data::export_shape_data_csv(&doc.diagram).into_bytes()),
        Format::Json => Ok(shape_data::export_shape_data_json(&doc.diagram).into_bytes()),
        Format::Vsd | Format::Vdx | Format::Other => doc.stored_native(),
    }
}

/// Encodes `doc`'s active page to PNG bytes at `dpi` (clamped to `72.0..=300.0` and
/// capped at `4_096 px` per axis via [`png::render_page_png_at_dpi`] / [`png::export_png_at_dpi`]).
pub fn encode_png_at_dpi(doc: &Doc, dpi: f64, fonts: &dyn Fonts) -> io::Result<Vec<u8>> {
    let opts = DrawOptions {
        for_print: true,
        include_background: true,
        page_fill: Some(officina_diagram::model::rgb(255, 255, 255)),
    };
    let mut decoded: std::collections::HashMap<officina_diagram::model::MediaId, crate::decode::Pixels> =
        std::collections::HashMap::new();
    for item in &doc.diagram.media {
        let tw = if item.natural_w > 0 { item.natural_w } else { 1024 };
        let th = if item.natural_h > 0 { item.natural_h } else { 1024 };
        if let Some(px) = crate::decode::decode_picture(&item.bytes, tw, th) {
            decoded.insert(item.id, px);
        }
    }
    match PinnedFonts::new() {
        Ok(pinned) => png::render_page_png_at_dpi(
            &doc.diagram,
            doc.page_idx,
            &pinned,
            &opts,
            dpi,
            |face| Some(pinned.face_bytes(face)),
            |mid| {
                decoded
                    .get(&mid)
                    .map(|p| (p.width, p.height, p.rgba.as_slice()))
            },
        ),
        Err(_) if decoded.is_empty() => png::export_png_at_dpi(&doc.diagram, doc.page_idx, dpi),
        Err(_) => png::render_page_png_at_dpi(
            &doc.diagram,
            doc.page_idx,
            fonts,
            &opts,
            dpi,
            |_| None,
            |mid| {
                decoded
                    .get(&mid)
                    .map(|p| (p.width, p.height, p.rgba.as_slice()))
            },
        ),
    }
    .map_err(io::Error::other)
}

/// Asynchronous file open/restore handle so the window stays responsive.
pub struct Loading {
    rx: mpsc::Receiver<(Result<Doc, ConvertError>, Vec<u8>)>,
}

impl Loading {
    pub fn start(name: &str, data: Vec<u8>, password: Option<&str>) -> io::Result<Self> {
        let name = name.to_string();
        let pw = password.map(str::to_string);
        Self::spawn(move || {
            let r = load_with(&name, &data, pw.as_deref());
            (r, data)
        })
    }

    pub fn restore(dir: PathBuf, name: &str) -> io::Result<Self> {
        let name = name.to_string();
        Self::spawn(move || match crate::doc::recover(&dir) {
            Ok((mut d, rec)) => {
                d.status = format!(
                    "Restored “{name}” ({} changes since last save).",
                    rec.actions
                );
                (Ok(d), Vec::new())
            }
            Err(e) => (
                Err(ConvertError::Failed(format!("Couldn't restore “{name}”: {e}"))),
                Vec::new(),
            ),
        })
    }

    fn spawn(
        f: impl FnOnce() -> (Result<Doc, ConvertError>, Vec<u8>) + Send + 'static,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("diagram-open".into())
            .stack_size(16 << 20)
            .spawn(move || {
                let _ = tx.send(f());
            })?;
        Ok(Loading { rx })
    }

    pub fn poll(&self) -> Option<(Result<Doc, ConvertError>, Vec<u8>)> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some((
                Err(ConvertError::Failed("opening the diagram stopped".into())),
                Vec::new(),
            )),
        }
    }
}
