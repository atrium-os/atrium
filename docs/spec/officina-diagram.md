# Officina Diagram (`atrium-diagram`): a native vector diagramming app for Atrium

**Status:** implemented 2026-12-02 (D0–D6 complete; FreeBSD 16 `arm64` HVF Vaahana VM gate 17/17 passed)

*Asked by Shankar, 2026-12-02:* a Visio-equivalent vector diagramming app in Atrium's Officina suite — clarifying whether `.vsdx` is open for clean-room implementation, whether Fresco's scenegraph needs extensions, and how the engine and app fit into Officina.

**Officina** ([officina.md](officina.md)) is Atrium's shared office engine. Following [NAMING.md](../NAMING.md), the user-facing app takes a plain descriptive name with the `atrium-` prefix: **`atrium-diagram`** (display name **Diagram**, app id `org.atrium.diagram`), backed by the headless engine crate **`officina-diagram`**.

Related specs: [officina.md](officina.md) (§2 pieces, §3 processes and trust, §4 files, §5 formats, §9 slides, §10 Pergola/Fresco, §17 decisions, §18 former non-scope), [pergola.md](pergola.md) (§10 ScrollView, §11 Canvas), [fresco-scene-groups.md](fresco-scene-groups.md), [fresco-rendering-stack.md](fresco-rendering-stack.md), [scrinium.md](scrinium.md), [tabula.md](tabula.md), [printing.md](printing.md), [opening-links.md](opening-links.md), [opening-files.md](opening-files.md), [limen.md](limen.md), [app-composition.md](app-composition.md), [LICENSING-POLICY.md](../LICENSING-POLICY.md).

---

## 0. Short answer

1. **Visio `.vsdx` / `.vssx` / `.vstx` is open to clean-room permissive implementation — and is NOT part of OOXML.**
   - `.vsdx` (drawings), `.vssx` (stencils), `.vstx` (templates), and `.vsdm`/`.vssm`/`.vstm` (macro-enabled) are **not** defined in ECMA-376 / ISO 29500 Parts 1/3/4 (WordprocessingML / SpreadsheetML / PresentationML). Instead, they sit atop **ISO/IEC 29500-2 (OPC)** ZIP packaging and are specified in Microsoft's Open Specification **`[MS-VSDX]`** (*Visio Graphics Service VSDX File Format*).
   - `[MS-VSDX]` is covered by Microsoft's Open Specifications IPR Notice and the **Microsoft Open Specifications Promise (OSP) / Community Promise** (irrevocable, royalty-free patent covenant not-to-sue for conforming implementations, no signed agreement needed). A clean-room MIT / Apache-2.0 implementation complies fully with [LICENSING-POLICY.md](../LICENSING-POLICY.md). We must **never** port or adapt `libvisio` (MPL-2.0, excluded from `scripts/licence-audit.py`).
2. **Fresco's scenegraph and wire protocol need NO extensions for v1.**
   - Fresco's production 2D stack (`fresco-protocol`, `fresco-scene-server`, `fresco-render-core`, `fresco-compute`) already ships filled compound Bézier paths with NonZero and EvenOdd fill rules and analytic AA (`ATRIUM_CORE_FILL`), in-place transform/opacity/clip updates (`ATRIUM_CORE_FILL_TRANSFORM`), native linear and affine-transformed radial gradients, 2D scene groups with exact isolated opacity (`group_flags::ISOLATE`) and arbitrary vector alpha masking (`group_flags::ALPHA_MASK`), rotated glyph runs (`ATRIUM_TEXT_GLYPH_TURN`), and raster textures (`ATRIUM_CORE_TEXTURE`).
   - Strokes, dashes, caps/joins, arrowheads, line jumps, hatch fills, NURBS/arc lowering, and drop shadows lower cleanly in userspace — matching Fresco's explicit architecture (*"Fresco never strokes: a client turns strokes, dashes and markers into fills"*).
   - One optional Fresco v2 primitive (**`ATRIUM_CORE_TEXTURE_XF`** `0x100E` — 2×3 affine + UV sub-rect + opacity + clip on textures, exposed as `pergola::Node::ImageXf`) was deferred from v1 and **landed in Wave 3** (`663ed30c0`, `26db19378`) as a shared optimization for Slides, Diagram, and Navigator.
3. **Seamless Officina & Atrium fit.**
   - **`officina-diagram`** (headless engine) + **`atrium-diagram`** (Pergola UI, one jailed process per open document, no network, no folder access).
   - **Native chunked format (`.odiagram`, `.ostencil`)** on `officina-core::container` (`DocKind::Diagram = 4`, `DocKind::Stencil = 5`) with lazy page/media loading, undoable ops, and crash-recovery journal.
   - **Foreign formats (`.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.odg`, `.svg`)** parsed exclusively inside the jailed `officina-convert` worker (`[[workers]]`, FreeBSD Capsicum `cap_enter()`, `RLIMIT_CPU`/`RLIMIT_AS`, zero XML/image parsers linked into `atrium-diagram`). Writers run in-process over our validated model.
   - **Platform integration:** Scrinium modern Save As (`Filter::save` + `ToParent::Published` + `atrium-open`), Tabula multi-format clipboard (native + SVG + PNG + text), Prelum printing via `officina-pdf`, Monstrator shape hyperlinks, persona overlay storage for autosave and custom stencils, and zero app-specific code in `portcullisd`.

---

## 1. Why build it this way

| | Microsoft Visio | LibreOffice Draw | draw.io / Electron web tools | Officina Diagram (`atrium-diagram`) |
|---|---|---|---|---|
| **Process & trust** | Monolithic Windows desktop app; parses untrusted `.vsdx`/`.vsd` and runs VBA in the user's session | Single process for every document and filter; C++ `libvisio` parser in-process | Browser/Electron runtime + JS bundle; large RAM footprint per window | One jailed process per document; foreign formats & pictures parsed in throwaway Capsicum/Portcullis worker jails |
| **Macros & external data** | VBA macros & live ODBC/Excel data refresh inside the editor | Basic/Python macros in-process | Plugins/scripts in JS runtime | Macros never run (kept inert byte-for-byte on `.vsdm` round-trip); external data connections stay cached/inert |
| **Vector & ShapeSheet model** | Full `[MS-VSDX]` ShapeSheet, glue, dynamic routing, stencils, layers, containers | Static shapes & basic glue; no ShapeSheet formulas; lossy `.vsdx` round-trip | Own XML format (`mxGraph`); lossy `.vsdx` import/export | Native ShapeSheet cell/formula model, static + dynamic glue, obstacle-avoiding router, masters/stencils, lossless opaque `.vsdx` round-trip |
| **UI & rendering** | Ribbon UI, Direct2D/GDI | VCL toolkit | HTML5 Canvas / SVG in Chromium | Native Pergola toolbar + stencil dock + inspector + command palette over Fresco retained vector fills |
| **Licence** | Proprietary | MPL-2.0 / LGPL | Apache-2.0 (Electron/Chromium stack) | MIT OR Apache-2.0 clean-room Rust (`scripts/licence-audit.py` clean) |

---

## 2. Pieces

In the built Officina codebase, `officina-draw` holds spreadsheet chart layout (`chart.rs`, depending only on `officina-grid`), while `officina-shapes` holds zero-dependency OOXML preset outlines and guide formulas. Rather than conflating charts with a ShapeSheet/connector engine, diagramming lives in its own headless crate **`officina-diagram`** alongside `officina-text`, `officina-grid`, and `officina-slides`:

```text
  atrium-diagram  (Pergola UI, f64 viewport canvas, stencil dock, inspector, commands)
        │
        ├── officina-diagram   (headless model, ShapeSheet engine, router, masters/stencils,
        │        │              layers, containers, ops/undo, .odiagram codec, DrawItem list,
        │        │              SVG writer, optional tiny-skia PNG exporter)
        │        ├── officina-core    (container DocKind::Diagram/Stencil, wire, history, journal)
        │        ├── officina-shapes  (187 OOXML presets, paths, shared arrow/dash helpers)
        │        └── officina-text    (rich text runs, shaping, bidi, PinnedFonts, paint_para)
        │
        ├── officina-convert   (default-features = false: writers, sealed encryption, launcher)
        ├── officina-pdf       (default-features = false: diagram.rs -> PDF via folium-*)
        ├── pergola / pergola-document (default-features = false: Faces) / limen
        └── atrium-open / monstrator / fresco-client

  atrium-types (system MIME table: registers .odiagram/.ostencil/Visio OPC/.odg for portcullis-toml)

  officina-convert (binary, feature = "read", runs in Portcullis [[workers]] + Capsicum jail)
        ├── zip.rs + xml.rs + opc.rs  (bounded ZIP/XML/OPC shared across docx/xlsx/pptx/vsdx)
        ├── vsdx/  (read.rs in worker; write.rs shared with app; TIFF -> PNG via raster.rs)
        ├── odg/   (read.rs in worker; write.rs shared with app)
        ├── svg/   (bounded read.rs in worker; write.rs in officina-diagram)
        └── pictures mode  (navigator-image w/ office feature: PNG/JPEG/GIF/SVG/WMF/EMF/BMP)
```

| Crate | Holds | Notes |
|---|---|---|
| `officina-core` | Add `DocKind::Diagram = 4` and `DocKind::Stencil = 5` to `container.rs` | Zero dependencies; existing CRC-32 chunked container, bounded `wire`, `history`, `journal` reused unchanged |
| `atrium-types` | Register the 9 diagram MIME types (`.odiagram`, `.ostencil`, `.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.vssm`, `.vstm`, `.odg`) under `Family::Document` with exact magic-byte checks in `atrium-types/src/lib.rs` | Required for `portcullis-toml::validate` to accept `atrium-diagram/atrium.toml` `[[opens]]` (§7.1) without altering exhaustive `Family` matches in `mail`/`portcullis-policy` |
| `officina-shapes` | Existing 187 OOXML presets + `Path`/`PathCmd`; optionally extract shared arrowhead geometry & dash-pattern constants used by Write, Slides, and Diagram | Zero dependencies; keeps Write/Slides/Diagram stroke lowering consistent |
| `officina-diagram` | Document/page/layer/master/stencil/shape/connector/container/Shape-Data model; ShapeSheet cell graph & formula evaluator; curve lowering (arcs/NURBS/splines → cubics); static/dynamic glue & orthogonal/curved obstacle-avoiding router; line jumps; undoable `DiagramOp`; `.odiagram`/`.ostencil` native codec; unified `DrawItem` display list; clean SVG serializer; PNG raster export (`tiny-skia` + `miniz_oxide`, consuming already-decoded RGBA buffers and `swash`/`PinnedFonts` glyph rasters — **no** image decoder linked) | No UI toolkit, no XML parser, no image decoder; fuzzed. Standalone builds repeat `[patch.crates-io] pathfinder_simd = { path = "../navigator-fonts/vendor/pathfinder_simd" }` (inherited from `officina-text` → `navigator-fontset`) |
| `officina-convert` | Extract shared `opc.rs` (deduplicating `.rels`/`[Content_Types].xml` across `docx`/`xlsx`/`pptx`/`vsdx`); add `vsdx::{read,write}` (`.vsdx`/`.vssx`/`.vstx`/`.vsdm`/`.vssm`/`.vstm`), `odg::{read,write}`, bounded `svg::read`; dispatch kinds `"vsdx"`, `"vssx"`, `"vstx"`, `"vsdm"`, `"vssm"`, `"vstm"`, `"odg"`, `"svg"` in `officina_convert.rs`; update `launch.rs` (`protect`/`unprotect`) to include `"odg"` in the ODF encryption branch and skip encryption probing for `"svg"` | Readers strictly behind `feature = "read"`; app links `default-features = false` |
| `officina-pdf` + `folium-content` | Add `officina-pdf/src/diagram.rs` (streaming multi-page & poster-tiled PDF export from `officina_diagram::draw::DrawItem`); add 3 PDF graphics-state ops to `folium-content/src/ops.rs`: line cap (`J`), line join (`j`), miter limit (`M`) | Runs in-process over our validated model; gradients use `GRADIENT_BANDS` for Prelum rasterizer compatibility |
| `atrium-diagram` | Pergola desktop app (`bin/atrium-diagram`), `f64`-camera vector canvas (`10%–800%` zoom), stencil dock, page tabs, layer panel, right-hand inspector, command palette, inline text editing, Scrinium/Tabula/Prelum/Monstrator wiring, autosave & crash recovery, `atrium.toml` | One jail per document; links `pergola-document` (`default-features = false` for `Faces`) and zero XML/image parsers; `local-decode` feature for tests/benchmarks only; repeats `[patch.crates-io] pathfinder_simd` |
| `pergola` *(small polish)* | Emit `ATRIUM_CORE_FILL_TRANSFORM` in `FrescoSurface` (`pergola/src/surface.rs`) when a `Node::Fill` changes only `transform`/`opacity`/`clip`; fix `offset_x` in `pergola/src/widgets/canvas.rs:114` | Zero Fresco protocol changes; benefits all Pergola vector apps |

---

## 3. Processes and trust

`atrium-diagram` inherits Officina's exact isolation model ([officina.md](officina.md) §3):

```text
  Scrinium picker ──fd──► portcullisd ──fd──► atrium-diagram (one jail per document)
                                                │  holds: this document's fd, persona autosave dir,
                                                │         Fresco window, Tabula, Limen (picker, print),
                                                │         Monstrator (open-uri); NO network, NO folders
                                                │
                                                ├── spawn ──► officina-convert (one-shot worker jail)
                                                │               own UID, 2 GiB / 2 CPU-min, no fs, no net,
                                                │               RLIMIT_CPU=60s, RLIMIT_AS=8 GiB, cap_enter()
                                                │               stdin (foreign file) -> stdout (.odiagram / .ostencil) + stderr (Report)
                                                │               (also normalizes TIFF -> PNG via raster.rs on import/insert)
                                                │
                                                └── spawn ──► officina-convert pictures (decode worker jail)
                                                                session-bounded image decode (PNG/JPEG/GIF/SVG/WMF/EMF/BMP)
```

*(Note: `officina-convert` emits `.odiagram` (`DocKind::Diagram = 4`) for `vsdx`/`vstx`/`vsdm`/`vstm`/`odg`/`svg` and `.ostencil` (`DocKind::Stencil = 5`) for `vssx`/`vssm`. Newly inserted or pasted images — including TIFF and SVG — route through `officina-convert` before entering the document so TIFFs are normalized to PNG in `officina-convert/src/raster.rs` and untrusted decoders never run in-process.)*

| Compromised component | Reaches | Does NOT reach |
|---|---|---|
| `officina-convert` (import jail) | The single foreign `.vsdx`/`.vssx`/`.odg`/`.svg` file on stdin, CPU/RAM up to its `rctl` + `RLIMIT` cap | Any other user file, network, Fresco display, Tabula, Arca, or the document process's memory |
| `officina-convert pictures` | Raw bytes of embedded images sent over its stdin pipe | Filesystem, network, other documents, display |
| `atrium-diagram` (document jail) | The single open diagram, its private autosave directory, user-picked stencils, its window | Other open diagrams or apps, any unpicked home folders, network (`network = "none"`), Arca secrets |

**Hard security invariants:**
1. **No parser in the editor core:** `atrium-diagram` links `officina-convert` with `default-features = false` and `officina-pdf` with `default-features = false`. Neither `quick-xml` nor `navigator-image` is linked into the shipped `atrium-diagram` binary (verified by `cargo atrium check` / dependency audit).
2. **Double sandboxing on import:** When installed, Portcullis spawns `officina-convert` in a throwaway `[[workers]]` jail (`memory = "2G"`, `cpu = "2m"`, no capabilities); `officina-convert` additionally applies `setrlimit(RLIMIT_CPU, 60)` / `setrlimit(RLIMIT_AS, 8 GiB)` and FreeBSD `cap_enter()` before parsing a single byte.
3. **Inert active content (Officina §5.3, D7):**
   - `.vsdm` / `.vssm` / `.vstm` VBA projects (`visio/vbaProject.bin`, signatures) **never execute** and are never parsed; they trigger a visible banner and `Report` `Kind::Inert` notice, and are preserved byte-for-byte in a validated opaque bag (following `officina-convert/src/xlsx/macros.rs`) on same-format Save unless the user chooses Save As `.vsdx`/`.odiagram`.
   - Embedded OLE objects (`visio/embeddings/*`) are never activated; their cached preview image is shown and the opaque part is kept inert on round-trip.
   - External data connections (`visio/data/connections.xml`, `recordsets.xml`) never connect to databases, SharePoint, or Excel workbooks; cached Shape Data `Property` values remain visible and editable locally, and the connection XML stays inert.
   - Shape hyperlinks (`Hyperlink` section) never auto-fetch; clicking requires a real user press and hands the URI to **Monstrator** (`open-uri = true`).
4. **Zero `portcullisd` app-specific code:** Reuse generic `[[workers]]`, `[[opens]]`, `atrium-open`, Scrinium Save picker, and Limen `picker`/`print` roles (per `AGENTS.md` review checklist).

---

## 4. Files and formats

### 4.1 Supported format matrix

| Format | Extensions | Read | Write | First phase | Notes |
|---|---|---|---|---|---|
| **Officina Diagram** *(native)* | `.odiagram` | Direct in-process (bounded `officina-core::container`) | In-process (streaming chunks) | **D1** | `DocKind::Diagram = 4`; lazy page & media chunk loading; optional `sealed` password encryption |
| **Officina Stencil** *(native)* | `.ostencil` | Direct in-process | In-process | **D1** | `DocKind::Stencil = 5`; reusable master library |
| **Visio Drawing** (`[MS-VSDX]`) | `.vsdx` | Jailed `officina-convert vsdx` | In-process `officina_convert::vsdx::write` | **D3** | Full OPC + ShapeSheet + connectors + masters + layers + opaque round-trip preservation |
| **Visio Stencil / Template** | `.vssx`, `.vstx` | Jailed `officina-convert vssx\|vstx` | In-process writer | **D3** | `.vssx` opens into stencil dock or standalone editor; `.vstx` (`mode = "view"`) instantiates a new untitled diagram so Save routes to Save As |
| **Visio Macro-Enabled** | `.vsdm`, `.vssm`, `.vstm` | Jailed `officina-convert vsdm\|vssm\|vstm` | In-process writer (inert VBA preserved byte-for-byte) | **D3** | Banner + Import Notes; macros never execute (D7); `.vstm` opens `mode = "view"` |
| **OpenDocument Drawing** (ODF 1.3) | `.odg` | Jailed `officina-convert odg` | In-process `officina_convert::odg::write` | **D5** | Natural peer of `.odt`/`.ods`/`.odp`; connectors (`draw:connector`), layers (`draw:layer-set`), styles |
| **SVG** | `.svg` | Jailed `officina-convert svg` (bounded subset) | In-process `officina_diagram::svg::write` | **D4** (export) / **D5** (import) | Clean standalone SVG export (`<g>` layers, `<defs>` gradients/markers, `<path>`, `<text>`) |
| **PDF** | `.pdf` | Opens in `atrium-pdf` (not edited) | In-process `officina-pdf/src/diagram.rs` | **D4** | Vector paths, subsetted fonts, deduplicated media, banded gradients, poster tiling & fit-to-page |
| **PNG** | `.png` | Inserted as picture via `officina-convert pictures` | In-process `officina_diagram::png::write` (`tiny-skia` + `miniz_oxide`, pre-decoded RGBA + `swash` glyphs) | **D4** | Configurable DPI (72 / 150 / 300 / 600 DPI) and transparent or opaque background |
| **Visio XML 2003–2010** | `.vdx` | *Deferred post-v1* | Native / `.vsdx` Save As | post-v1 | Same ShapeSheet XML vocabulary; straightforward converter addition later |
| **Visio Legacy Binary** | `.vsd` | *Deferred post-v1* (import-only via `officina-convert/src/cfb.rs`) | Native / `.vsdx` Save As | post-v1 | Mirrors Officina D8 (`.doc`/`.xls`/`.ppt`) |

### 4.2 Native container layout (`.odiagram` and `.ostencil`)

Built directly on `officina-core::container` (`"OFFICINA"` header, `VERSION = 0`, CRC-32 per chunk, trailing `INDEX`, `"OFCNEND\0"` trailer):

| Chunk kind | Contents | Lazy? |
|---|---|---|
| `1` `DOC_META` | Document properties, unit/scale defaults, theme palette & font scheme, stylesheets, color table, face names, page directory (`PageId`, name, size, background flag, chunk index) | Loaded on open |
| `2` `MASTERS` | Document masters index + master shape definitions (geometry, cells, connection points, icon thumbnails) | Loaded on open |
| `3` `PAGE` *(one per page)* | PageSheet (size, scale, grid/ruler settings, routing/jump settings), layers, shape tree, 1D connectors, `<Connects>` glue graph, comments, page-level opaque bags | **Lazy** (loaded on view/export/search) |
| `4` `MEDIA` *(one per asset)* | Content-addressed media blob (MIME + raw bytes + natural `(w, h)`), deduplicated across pages & masters | **Lazy** (loaded on viewport decode) |
| `5` `PREVIEW` *(optional)* | Pre-rendered small page/media thumbnails for fast page-bar & stencil-dock browsing | **Lazy** |
| `6` `OPAQUE_VSDX` *(one per inert part)* | Validated inert parts (`vbaProject.bin`, OLE `visio/embeddings/*`, `visio/data/*`, unknown OPC parts & rels) for lossless `.vsdx`/`.vsdm` round-trip. Each part is stored in its own chunk `<= 64 MiB` (respecting `officina_core::container::Limits::max_chunk`) with strict OPC `path_ok` validation (no `..`, no leading `/`, no control chars) | **Lazy** (read only on foreign Save) |

Every length, count, nesting depth, and chunk size is validated by `officina_core::wire::Reader` before allocation, and all decoded `f64`/`f32` coordinates, dimensions, and angles reject `NaN` and `±Inf` outright. Crash recovery uses `officina_core::journal` (`base.<g>.odiagram` + `journal.<g>`), identical to `atrium-slides/src/doc.rs`.

### 4.3 `[MS-VSDX]` technical anatomy & round-trip contract

#### OPC package structure & namespaces
- **Core parts:** `[Content_Types].xml`, `_rels/.rels`, `docProps/{core,app,custom}.xml`, `visio/document.xml` (+ `_rels/document.xml.rels`: `Colors`, `FaceNames`, `StyleSheets`, `DocumentSheet`, `DocumentSettings`), `visio/pages/pages.xml` → `visio/pages/pageN.xml` (+ `_rels/pageN.xml.rels`), `visio/masters/masters.xml` → `visio/masters/masterN.xml` (and `<MasterShortcut>`), `visio/windows.xml`, `visio/theme/themeN.xml`, `visio/media/*`, `visio/comments.xml`, and inert `visio/embeddings/*`, `visio/data/{connections,recordsets}.xml`, `visio/vbaProject.bin`.
- **Content types:** `application/vnd.ms-visio.{drawing,stencil,template}[.macroEnabled].main+xml`, plus `page+xml`, `pages+xml`, `master+xml`, `masters+xml`, `windows+xml`, `comments+xml`, `connections+xml`, `recordsets+xml`.
- **Namespaces:** Visio 2013+ uses `http://schemas.microsoft.com/office/visio/2012/main` (baseline `[MS-VSDX]` XSD also references `http://schemas.microsoft.com/office/visio/2011/1/core`). Because `officina-convert/src/xml.rs` currently retains raw prefixes without resolving `xmlns`, `vsdx::read` uses `quick_xml::NsReader` (or adds bounded namespace/local-name resolution helpers in `opc.rs`) to accept both Visio namespaces while matching by local name; the writer emits standard `2012/main`.
- **Shared OPC helper:** Extract a clean `officina-convert/src/opc.rs` (deduplicating `.rels` and `[Content_Types].xml` parsing currently repeated in `docx/read.rs`, `xlsx/read.rs`, and `pptx/read.rs`).

#### Coordinate system & 2D transform
- **Origin & internal units:** **Bottom-left `(0, 0)`**, Y-up. Cached numeric `V` attributes are always in Visio's internal units — **inches (`IN`)** for lengths and **radians (`RAD`)** for angles — regardless of display unit `U` (`MM`, `CM`, `PT`, `FT`, `DL`, `DEG`, `%`, etc.). Y is inverted (`y_screen = PageHeight - y_visio`) only at display-list lowering.
- **Exact local → parent transform** for `<Shape>` direct cells (`PinX`, `PinY`, `LocPinX`, `LocPinY`, `Width`, `Height`, `Angle` CCW radians, `FlipX`, `FlipY`):
  $$M_{\text{shape}} = T(\text{PinX}, \text{PinY}) \cdot R(\text{Angle}) \cdot S(\text{FlipX} ? -1 : 1,\; \text{FlipY} ? -1 : 1) \cdot T(-\text{LocPinX}, -\text{LocPinY})$$
- **Group child coordinates:** Group children's cached `V` values live directly in their parent group's bottom-left `(0..GroupWidth, 0..GroupHeight)` inch coordinate space — no extra implicit group scale factor is applied on read.
- **Text Transform & un-mirrored glyphs:** A shape's text block uses its own `TxtPinX`, `TxtPinY`, `TxtLocPinX`, `TxtLocPinY`, `TxtWidth`, `TxtHeight`, `TxtAngle` cells:
  $$M_{\text{text}} = M_{\text{shape}} \cdot T(\text{TxtPinX}, \text{TxtPinY}) \cdot R(\text{TxtAngle}) \cdot T(-\text{TxtLocPinX}, -\text{TxtLocPinY})$$
  Per `[MS-VSDX]`, `FlipX`/`FlipY` mirrors the text box's *position* within the shape without mirroring glyph outlines — when the composed shape/group transform has negative determinant or mirrored axes, `officina-diagram::draw` un-flips the text box's local axes around its center before emitting glyph runs so flipped shapes never render backwards text.

#### Masters, StyleSheets & inheritance semantics
- `<Shape ID=".." Type="Shape|Group|Guide|Foreign" Master="mId" MasterShape="sId" LineStyle=".." FillStyle=".." TextStyle="..">`.
- **Override chain:** Local `<Shape>` cell/row → Master shape (`masterN.xml`) → `StyleSheet` chain (`document.xml`) → Visio built-in defaults.
- **Master + Group subshape resolution:** A top-level shape with `Master="mId"` and no `MasterShape` binds to the master's root `<Shape>`. Subshapes inside a master-instantiated `Group` carry only `MasterShape="sId"` (no `Master` attribute): they inherit `Master="mId"` from their nearest enclosing ancestor and resolve `sId` recursively inside `masterN.xml`.
- **Per-channel StyleSheet chains:** `LineStyle`, `FillStyle`, and `TextStyle` walk three **independent** inheritance chains in `document.xml` (`<StyleSheet LineStyle=".." FillStyle=".." TextStyle="..">`), each cycle-guarded up to `MAX_INHERIT_DEPTH = 32`.
- **Deletion & inheritance flags:**
  - `Del="1"` on a `<Section>` or `<Row>` explicitly suppresses the inherited master section/row.
  - `F="Inh"` inherits the formula from the master/style; `F="No Formula"` clears an inherited formula.
- **Row matching rules:**
  - Indexed sections (`Geometry`, `Character`, `Paragraph`, `Tabs`, `Field`, `Layer`, `FillGradient`, `LineGradient`, `Reviewer`, `Scratch`) match by `IX`. Geometry uses 0-based section `IX` (`0..k`) and 1-based row `IX` (`1..m`).
  - Named sections (`User`, `Property`, `Control`, `Actions`, `Hyperlink`, `ActionTag`) match by `N`.
  - `Connection` rows may match by `IX` **or** `N`, mutually exclusive on a single `<Row>`.

#### Critical `[MS-VSDX]` schema rule: direct cells vs. sections
- Single-row ShapeSheet sections (Shape Transform, 1-D Endpoints, Line Format, Fill Format, Text Transform, Text Block Format, Protection, Glue Info, Page Properties, Page Layout, Shape Layout, Ruler & Grid, Image/Group/Misc/Quick Style/Theme Properties) are serialized as **direct `<Cell N=".." V=".." U=".." F=".." E=".."/>` children** of `<Shape>`, `<PageSheet>`, `<DocumentSheet>`, or `<StyleSheet>`, **not** wrapped in `<Section>`.
- Only multi-row sections use `<Section N=".."><Row ...><Cell .../></Row></Section>`.

#### Round-trip preservation & fidelity reporting
- Every untouched cell preserves its raw `(V, U, F, E)` attributes; unknown ShapeSheet sections/rows/cells are stored in bounded per-shape opaque bags and re-emitted on `.vsdx` save.
- Every conversion emits a structured `officina_convert::report::Report` (`Kind::Approximate`, `Kind::Inert`, `Kind::Dropped` with deduplicated counts and up to 3 examples) surfaced in the app's **Import Notes** panel — zero silent data loss.

#### Hostile-input bounds (enforced before allocation)
In addition to `officina-convert/src/zip.rs` (`MAX_ENTRIES = 20_000`, `MAX_NAME = 1024`, `MAX_ENTRY = 4 GiB`, `MAX_TOTAL = 16 GiB`, `MAX_RATIO = 1000`, CRC-32 check, reject ZIP encryption) and `officina-convert/src/xml.rs` (`MAX_ELEMENTS = 1<<24`, `MAX_DEPTH = 256`, `MAX_TEXT = 1 GiB`, explicit `Event::DocType` refusal), `officina-diagram`, `vsdx::read`, `odg::read`, and `svg::read` enforce:

| Resource | Hard ceiling | Behavior if exceeded |
|---|---|---|
| Pages per document | `MAX_PAGES = 1_000` | Bounded refusal |
| Masters per document / stencil | `MAX_MASTERS = 4_096` | Bounded refusal |
| Shapes per page (all nesting levels) | `MAX_SHAPES_PER_PAGE = 50_000` | Bounded refusal |
| Group nesting depth | `MAX_GROUP_DEPTH = 32` | Bounded refusal |
| StyleSheet / BackPage inheritance chain | `MAX_INHERIT_DEPTH = 32` | Cycle guard; break + `Report` note |
| Geometry sections / rows per section | `MAX_GEOM_SECTIONS = 128`, `MAX_GEOM_ROWS = 8_192` | Bounded refusal |
| NURBS / Spline degree & control points | `degree in 1..=25`, `MAX_CTRL_PTS = 4_096` | Reject malformed curve |
| Adaptive curve lowering segments | `MAX_CURVE_SEGMENTS = 1_024` / row, `MAX_SHAPE_SEGMENTS = 16_384` / shape | Clamp subdivision + `Kind::Approximate` |
| Connects per page | `MAX_CONNECTS = 100_000` | Bounded refusal |
| Orthogonal router grid & expansions | Spatial-windowed grid `<= 512 × 512`, `MAX_ROUTE_EXPANSIONS = 4_096` / connector, `MAX_REROUTES_PER_FRAME = 256` | Deterministic L/Z fallback (never stalls) |
| Line-jump crossings | `MAX_JUMPS_PER_CONNECTOR = 64`, `MAX_JUMPS_PER_PAGE = 4_096` | Skip additional bridges cleanly |
| Layers per page | `MAX_LAYERS = 256` | Bounded refusal |
| Shape Data (`Property`) / `User` rows per shape | `MAX_PROPS_PER_SHAPE = 1_024` | Bounded refusal |
| Per-shape text & fields | `MAX_TEXT_PER_SHAPE = 256 KiB`, `MAX_FIELDS_PER_SHAPE = 256` | Bounded refusal |
| Formula length / AST depth / eval steps | `4_096` bytes / depth `64` / `100_000` cell evals per recalc | Abort cycle / cap + `Kind::Approximate`; reject `NaN`/`Inf` |
| Embedded media assets | `MAX_MEDIA_BYTES = 16 MiB` (matches `officina_convert::pictures::MAX_INPUT`), `MAX_MEDIA_ITEMS = 10_000`, `MAX_MEDIA_TOTAL = 512 MiB`, `MAX_PIXELS = 256 MiB`, `MAX_TIFF_SIDE = 16_384` | Reject oversized image with `Kind::Dropped` note |
| Opaque per-shape XML bags | `MAX_OPAQUE_CELLS_PER_SHAPE = 1_024`, `MAX_OPAQUE_BYTES_PER_SHAPE = 256 KiB`, `MAX_OPAQUE_XML_TOTAL = 32 MiB` | Drop excess opaque XML with `Kind::Dropped` note |
| Opaque inert OPC parts (`vbaProject.bin`, embeddings, data) | `MAX_PART = 64 MiB` (1 chunk per part), `MAX_OPAQUE_TOTAL = 256 MiB`, strict `path_ok` | Drop excess/invalid part with `Kind::Dropped` note |
| SVG import (`svg::read`, D5) | `MAX_SVG_BYTES = 16 MiB`, `<use>` depth `<= 16`, total expanded nodes `<= 50_000`; refuse `<filter>`, `<foreignObject>`, `<script>`, external `href` | Bounded refusal / `Kind::Dropped` note |

---

## 5. Core engine (`officina-diagram`)

### 5.1 Multi-page drawings, drawing scales, and background pages
- Each `Page` owns its own `PageWidth` and `PageHeight` (stored in `f64` inches internally), orientation, **drawing scale** (`PageScale` / `DrawingScale`, e.g., `1 in = 10 ft` or `1 cm = 1 m` with unit-aware ruler/dimension display), snap grid spacing, and optional **auto-expand** (canvas grows in page-sized tiles when shapes are dragged past the page boundary, matching Visio's Auto Size).
- Foreground pages may reference a **Background page** (`Background = true`, `BackPage = Some(PageId)`), which may itself chain to another background page (cycle-checked up to `MAX_INHERIT_DEPTH`). Background pages render beneath foreground content (non-selectable on the foreground page) for reusable title blocks, borders, legends, and watermarks. When a background page's dimensions differ from its foreground page, they align at Visio's **bottom-left `(0, 0)` origin**.

### 5.2 Geometry & curve lowering
Every `<Section N="Geometry" IX="i">` carries section flags (`NoFill`, `NoLine`, `NoShow`, `NoSnap`, `NoQuickDrag`) and an ordered list of rows lowered to `f64` cubic Bézier paths (`MoveTo`, `LineTo`, `CubicTo`, `Close`).

**Open vs. closed paths & compound fill rule:** `[MS-VSDX]` has no `ClosePath` row type — a subpath is closed iff its final point equals its opening `MoveTo`/`RelMoveTo` point within tolerance (`1e-5 in`) or is a standalone `Ellipse` row; multi-subpath filled shapes render using **EvenOdd** fill semantics. Every row validates finite `f64` inputs before lowering.

| Visio Row Type | Parameters | Lowering to Cubic Béziers (`f64`) & Edge-Case Guards |
|---|---|---|
| `MoveTo` / `LineTo` | `(X, Y)` | Direct move / line in shape-local inches |
| `RelMoveTo` / `RelLineTo` | `(X, Y)` | Multiply by `(Width, Height)` |
| `ArcTo` | `(X, Y, A)` (`A` = bow distance from chord midpoint) | Solve circle center & radius from chord + bow; emit ≤ 4 cubic arcs. Guard zero-length chord (`dist < 1e-9` → no-op) and flat bow (`|A| < 1e-9` → `LineTo`) |
| `EllipticalArcTo` / `RelEllipticalArcTo` | `(X, Y, A, B, C, D)` (point `(A,B)`, major angle `C`, aspect `D`) | For `RelEllipticalArcTo`, scale **only `X, Y, A, B`** by `(Width, Height)` — **never** scale angle `C` or aspect ratio `D`. Transform into unit-circle frame, emit ≤ 4 cubics. Guard `D <= 0`, zero chord, or `(A,B)` collinear with endpoints → fallback to `LineTo` |
| `Ellipse` | `(X, Y, A, B, C, D)` (center, major pt, minor pt) | Standalone closed 4-segment `k = 0.5522847498` affine-mapped ellipse (does not require a preceding `MoveTo`) |
| `RelCubBezTo` | `(X, Y, A, B, C, D)` | Scale control points `(A,B)`, `(C,D)`, end `(X,Y)` by `(Width, Height)` |
| `RelQuadBezTo` | `(X, Y, A, B)` | Degree-elevate quadratic to exact cubic Bézier |
| `PolylineTo` | `(X, Y, A)` (`A`'s **`F` attr** holds `POLYLINE(xType, yType, x1, y1, ...)`; `V` is empty/`0`) | Parse `F` even on the read fast path; expand vertex list (`0` = relative, `1` = local) to `LineTo` sequence, capped at `MAX_CTRL_PTS` |
| `NURBSTo` | `(X, Y, A, B, C, D, E)` (`E`'s **`F` attr** holds `NURBS(knotLast, degree, xType, yType, x1, y1, k1, w1, ...)`; `V` is empty/`0`) | Parse `F` even on the read fast path. Prepend implicit start point (current pen, knot `C`, weight `D`) and append implicit end point (`(X, Y)`, knot `A`, weight `B`). Validate `degree in 1..=25`, all weights `> 0`, non-decreasing knot vector; lower via rational Cox–de Boor + adaptive subdivision (`tol = 1e-4 in`, capped at `MAX_CURVE_SEGMENTS = 1_024` / row, `MAX_SHAPE_SEGMENTS = 16_384` / shape) |
| `SplineStart` + `SplineKnot` | `(X, Y, A, B, C, D)` + knots (`degree D in 1..=25`) | Convert B-spline spans to piecewise Bézier / adaptive cubics (capped at `MAX_CURVE_SEGMENTS`); ignore orphan `SplineKnot` without preceding `SplineStart` (log `Kind::Approximate`) |
| `InfiniteLine` | `(X, Y, A, B)` | Construction/guide line through `(X,Y)` and `(A,B)` clipped to viewport bounds; omitted from print/PDF/SVG output |

### 5.3 Reactive ShapeSheet formula engine
- **Read fast path (with two mandatory `F`-attribute exceptions):** Because `[MS-VSDX]` writes each cell's cached evaluated value `V`, opening and rendering any valid `.vsdx` uses `V` immediately for nearly all cells — **except** `NURBSTo`'s `E` cell and `PolylineTo`'s `A` cell, where `[MS-VSDX]` stores `NURBS(...)` / `POLYLINE(...)` tuples strictly in the `F` (formula) attribute while leaving `V` empty or `0` (§5.2). `vsdx::read` parses `F` for those two geometry rows unconditionally.
- **Reactive evaluation on edit/resize/move:** When a user moves, resizes, rotates, drags a control handle, edits Shape Data, or changes a page/theme property, `officina-diagram` marks dirty cells in a **shape/page dependency DAG** and re-evaluates dependents in topological order (capped at `100_000` evaluations per edit; cycles resolve deterministically without looping; non-finite `NaN`/`Inf` results fail cleanly to a safe fallback):
  - **Built-in references:** local cells (`Width`, `Height`, `PinX`, `LocPinX`, `Angle`, `BeginX`, `EndX`, `TxtPinX`, `Geometry1.X1`, `Controls.Row_1`, `Prop.Cost`, `User.foo`, `Scratch.X1`), cross-shape (`Sheet.N!Cell`), page (`ThePage!PageWidth`), document (`TheDoc!Cell`), and parent group (`Sheet.Parent!Width`).
  - **Core function set (v1):** arithmetic & comparisons (`+ - * / ^ & = <> < <= > >=`), `IF`, `AND`, `OR`, `NOT`, `GUARD`, `SETATREF` / `SETATREFEXPR`, `MIN`, `MAX`, `ABS`, `SIGN`, `INT`, `ROUND`, `FLOOR`, `CEILING`, `MODULUS`, `SQRT`, `POW`, `PI`, `SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN2`, `RAD`, `DEG`, `BOUND`, `THEMEVAL`, `THEMEGUARD`, `RGB`, `HSL`, `TINT`, `SHADE`, `PAR`, `PNT`, `PNTX`, `PNTY`, `LOC`, `_WALKGLUE`, `BEGTRIGGER`, `ENDTRIGGER`, `CONTAINERSHEETREF`, `CALLOUTTARGETREF`, `STRSAME`, `FORMAT`, `PAGENUMBER`, `PAGECOUNT`.
  - **Unit engine:** Parses and converts Visio display units (`IN`, `FT`, `YD`, `MI`, `MM`, `CM`, `M`, `KM`, `PT`, `P`, `DEG`, `RAD`, `DL`, `%`, `STR`) into canonical `f64` internal units while preserving each cell's display unit `U`.
  - **Fallback & preservation:** Any untouched cell retains its original `F` and `U` verbatim for `.vsdx` save. If an edit invalidates a cell containing an unimplemented Visio function, the engine keeps its cached `V` static and records a `Kind::Approximate` note.

### 5.4 1D connectors, glue, routing, line jumps, and arrowheads
- **1D shapes:** Identified by `BeginX`, `BeginY`, `EndX`, `EndY` (and `ObjType = 2` for routable connectors). Their local frame updates automatically from endpoints (`Width = hypot(EndX - BeginX, EndY - BeginY)`, `Angle = atan2(EndY - BeginY, EndX - BeginX)`), while routed connectors hold page-aligned `Geometry1` polylines or curves.
- **Connection points (`Connection` section):** Each shape declares zero or more ports `(X, Y, DirX, DirY, Type)` where `Type` is inward (`0`), outward (`1`), or both (`2`), and `(DirX, DirY)` specifies preferred approach direction. Built-in shapes default to N/S/E/W perimeter ports plus user-added custom ports.
- **Glue graph (`<Connects>`):**
  - `FromPart` identifies the glued source: `9` (`visBegin`), `12` (`visEnd`), or `100 + n` (shape-to-shape control/connection point).
  - **Static glue (`ToPart = 100 + n`):** Pin-to-connection-point; endpoint tracks that exact port (including rotation/flip of the target shape, and ports on subshapes nested inside a `Group` resolved through the group's composed page affine).
  - **Dynamic glue (`ToPart = 3`, `visWholeShape`):** Shape-to-shape (including group subshapes); the router automatically selects the best perimeter port / boundary intersection on the target shape as either shape moves, updating `BeginX`/`BeginY`/`EndX`/`EndY` and maintaining Visio-compatible `PAR(PNT(...))` / `BEGTRIGGER`/`ENDTRIGGER` formulas on `.vsdx` export.
- **Routing engine (`ShapeRouteStyle` & `ConLineRouteExt`):**
  - **Right-angle / orthogonal (`ShapeRouteStyle = 1`):** Spatial-windowed visibility-grid orthogonal A* router (grid `<= 512 × 512`, `MAX_ROUTE_EXPANSIONS = 4_096` per connector with deterministic L/Z fallback) with bend-count penalty, obstacle avoidance around non-connected 2D shapes (respecting `ShapeLayout` clearance/avenue margins), port exit-direction preference, and segment consolidation (merging collinear segments and avoiding overlapping parallel trunks). Supports manual waypoint overrides (user drags a mid-segment to lock a bend).
  - **Overlapping shapes & self-loops:** When source and target bounding boxes overlap, fall back cleanly to a direct/short L-bridge between ports/centers without failing A*. When `Begin` and `End` glue to the **same shape** (self-loop), route an external loop around the nearest clear perimeter corner/side with explicit clearance.
  - **Straight (`ShapeRouteStyle = 2` / `16` center-to-center):** Direct segment trimmed to shape boundaries (for dynamic glue) or ports.
  - **Curved (`ConLineRouteExt = 2`):** Smooth cubic Bézier / NURBS spline derived from orthogonal control polyline or tangent-matched port exits.
  - **Tree / Hierarchy / Org / Network styles (`ShapeRouteStyle = 3..15, 17..22`):** Shared-bus orthogonal routing for org charts and tree diagrams.
  - **Live rerouting:** Moving or resizing a shape marks only incident glued connectors and connectors whose bounding box intersects the moved obstacle's old/new AABB (capped at `MAX_REROUTES_PER_FRAME = 256`; remaining connectors settle on drop), keeping drag updates within 1 frame.
- **Line jumps / bridges:** Page-level `LineJumpCode` (`0`=none, `1`=horizontal jumps, `2`=vertical jumps, `3`=last routed, `4`=top z-order, `5`=bottom z-order) and `LineJumpStyle` (`0`=arc, `1`=gap, `2`=square, `3`=jump-all), plus per-connector overrides (`LineJumpCode`, `ShapeSplit`, `ShapeSplittable`). Lowered at display-list build time by intersecting orthogonal/straight connector segments (spatial sweep-line, bounded to `MAX_JUMPS_PER_CONNECTOR = 64` and `MAX_JUMPS_PER_PAGE = 4_096`; extra crossings skip bridges) and inserting small arc/square/gap subpaths.
- **Arrowheads & shaft trimming:** Supports Visio `BeginArrow`/`EndArrow` (`0` = none, `1..45` covering filled/open/stealth/crow's-foot/ERD/UML inheritance/aggregation/composition/diamond/circle/slash/dimension ticks) and `BeginArrowSize`/`EndArrowSize` (`0..6`). Shaft endpoints are trimmed back cleanly to the marker throat so thick strokes never poke past sharp arrow tips.
- **Connector labels:** Positioned along the connector (`TxtPinX`/`TxtPinY`, draggable along path parameter `t`) with an optional opaque background fill (`TextBkgnd`, defaulting to page background) that masks the line cleanly behind the text.

### 5.5 Masters, stencils, and built-in libraries
- A **Stencil** (`.ostencil` or `.vssx`) is a collection of `Master` definitions (name, prompt/tooltip, icon preview, base shape tree, ShapeSheet cells, connection points, Shape Data schema).
- Dragging a master onto a page copies the master into the document's `MASTERS` chunk (if not already present) and instantiates a `<Shape Master="mId">` that inherits cells from the document master — matching Visio's exact self-contained document semantics (editing the document master updates all non-overridden instances; documents remain portable without external stencil files).
- **Clean-room built-in stencil packs (MIT / Apache-2.0, shipped with `atrium-diagram`):**
  1. **Basic Shapes** (rectangles, rounded rects, ellipses, polygons, callouts, frames, brackets, text blocks)
  2. **Flowchart** (process, decision, terminator, data/I/O, document, subprocess, database, delay, merge, off-page reference)
  3. **UML** (class, interface, package, component, actor, use case, lifelines, activation bars, states, notes, inheritance/realization/composition/aggregation connectors)
  4. **Network & Cloud Architecture** (server, cluster, router, switch, firewall, load balancer, database, storage, queue, workstation, client, cloud boundary, VPN tunnel — clean geometric vector icons)
  5. **Org Chart** (executive, manager, position, assistant, vacancy, team frame)
  6. **ER / Database** (entity, weak entity, table with attribute rows, crow's-foot 1:1 / 1:N / 0..N / M:N connectors)
  7. **Cross-Functional / BPMN** (swimlane pools, lanes, phase separators, start/intermediate/end events, task, gateway, data object)

### 5.6 Layers, containers, swimlanes, callouts, Shape Data, and text
- **Layers:** Per-page `Layer` table (`IX`, `Name`, `Color`, `Visible`, `Print`, `Active`, `Lock`, `Snap`, `Glue`). Each shape holds a `LayerMember` list of layer indices obeying Visio's exact multi-layer rules:
  - A shape with an **empty `LayerMember`** is always visible, printable, snappable, gluable, and unlocked (unless it is a subshape inside a `Group`, in which case it **inherits its parent Group's `LayerMember`**).
  - For shapes assigned to **multiple layers**, `Visible`, `Print`, `Snap`, `Glue`, and `Lock` combine by **logical OR** (visible if *any* member layer is visible; locked if *any* member layer is locked).
  - Layer `Color` override applies only when a shape belongs to a **single** layer with color override active.
- **Containers, Lists, Swimlanes & Callouts:** Modeled via Visio's `User.msvStructureType` (`"Container"`, `"List"`, `"Callout"`) and `Relationships` (`DEPENDSON(...)`) topology:
  - **Containers:** Auto-expand with configurable margin when members are dropped in or moved; moving a container moves all its members; deleting offers keep/delete members.
  - **Lists / Swimlanes:** Ordered horizontal or vertical stacks of lanes/phases that reflow cleanly when lanes are inserted, reordered, or resized (cross-functional flowcharts).
  - **Callouts:** Anchored to a target shape (`CALLOUTTARGETREF()`); tail endpoint follows the target as it moves.
- **Shape Data (`Property` section) & Data Graphics:** Structured key/label/type (`String`, `FixedList`, `Number`, `Boolean`, `VariableList`, `Date`, `Duration`, `Currency`)/format/value rows editable in the inspector and bindable to text fields (`<fld>`). Imported Visio Data Graphics (`MasterType="DataGraphic"`) preserve their definitions and cached subshapes on round-trip; native Data Graphics support Color-by-Value, Text Callout, Data Bar, and Icon Set rules.
- **Rich text & fields:** Uses `officina-text::TextDoc` inside every shape (inheriting `PinnedFonts`, `rustybuzz` shaping, `unicode-bidi`, line wrapping, and underline/strike/color runs), mapping Visio `<cp>`/`<pp>`/`<tp>`/`<fld>` markers cleanly and updating dynamic fields (page number, page count, date, Shape Data values) automatically.

### 5.7 Editing transactions, clipboard re-binding, z-order, groups, and display list
- **Undo/redo & live drag granularity:** Every model mutation is a `DiagramOp` implementing `officina_core::history::Op` (returning its exact inverse). During interactive `PointerMove` drags (shape move, resize, rotate, handle drag, connector reroute, container auto-fit), edits preview live in memory **without** pushing intermediate frames to `History` or the autosave `journal`; releasing (`PointerUp`) commits a single compound `Transaction<DiagramOp>`, and pressing `Escape` reverts the preview cleanly without disturbing the redo stack.
- **Copy/paste & Duplicate glue/ID re-binding:** Copying or duplicating a selection allocates fresh `ShapeId`s, remaps all internal `<Connects>`, `Sheet.N!`, Container, and Callout references between copied shapes to the new IDs, detaches any connector endpoint glued to an *unselected* external shape into free page coordinates, and bundles referenced `Master` definitions inside the `application/vnd.atrium.officina-diagram` clipboard payload so cross-document paste stays self-contained.
- **Z-order & Group editing:** Supports `Bring to Front`, `Send to Back`, `Bring Forward`, and `Send Backward` (within the active page or group), `Group` / `Ungroup` (converting child/parent coordinates accurately while preserving glue to subshapes), and double-click / `Enter` **in-group editing** (editing child shapes without ungrouping).
- **Unified display list:** `officina_diagram::draw::draw_page(doc, page_idx, fonts, opts)` produces a backend-agnostic `Vec<DrawItem>` (paths with `FillRule`, solid/linear/radial/hatch paints, stroked-or-raw outlines with caps/joins/dashes/arrowheads, raster pictures, clipped/isolated groups, and shaped text runs with 2D `Xform`). Screen rendering (`atrium-diagram`), thumbnails, PDF export (`officina-pdf`), SVG export, and PNG export all consume this single display list so screen and print cannot drift apart.

---

## 6. Rendering, Fresco scenegraph, and Pergola UI

### 6.1 Fresco scenegraph verdict: NO protocol extension needed for v1

Production Atrium/Pergola/Officina apps render through the Rust **`fresco-protocol` + `fresco-client` + `fresco-scene-server` + `fresco-render-core` + `fresco-compute`** stack *(note: `libfresco/` is the legacy C ivshmem library)*.

Audit of every Visio vector capability against Fresco's existing opcodes (`fresco-protocol/src/lib.rs`, `fresco-compute/src/{lib,fill}.rs`, `fresco-compute/shaders/raster.comp`, `fresco-render-core/src/pack.rs`):

| # | Diagramming Capability | Already in Fresco / Pergola | Lowering / Userspace Strategy | Needs Fresco Extension? |
|---|---|---|---|---|
| 1 | **Vector paths** (lines, quad/cubic Béziers, arcs, NURBS, splines, compound, NonZero & EvenOdd) | `ATRIUM_CORE_FILL` (`0x1004`, `FillParams`): `MOVE`/`LINE`/`QUAD`/`CUBIC`/`CLOSE`, `FillRule::{NonZero, EvenOdd}`, analytic signed-area AA, target-space flattening (`TOLERANCE = 0.25 px` — crisp at 800%+ zoom) | Lower Visio arcs, `Ellipse`, `NURBSTo`, `SplineStart`/`SplineKnot`, `PolylineTo` to cubics in `officina-diagram` | **No** |
| 2 | **Strokes** (width, caps, joins, miter limit, dashes/offsets, arrowheads, line jumps) | Fresco intentionally never strokes (`FILL` only). `pergola/src/shape.rs` already lowers width, `Cap::{Butt,Round,Square}`, `Join::{Miter,Round,Bevel}`, `miter_limit`, and `dash` via `tiny-skia-path` (BSD-3) | Lower arrowheads (with shaft trimming) and connector line-jumps/bridges into filled paths in `officina-diagram` | **No** |
| 3 | **Fills & compositing** (solid, linear/radial gradients, hatch/pattern, opacity, group opacity, clip rect/path, shadows, blend modes) | `FillPaint::{Solid, Linear, Radial}` (`FILL_MAX_STOPS = 16`, pad spread, affine-inverted elliptical/rotated radials), per-fill `opacity`, `ATRIUM_CORE_GROUP` (`0x1006`) with `group_flags::ISOLATE` (`ISOLATE_DEPTH = 4` zero-VRAM-pass exact group opacity), `group_flags::ALPHA_MASK` (arbitrary AA vector clipping), per-pixel rect clip (`CLIP_IN_RASTER`) | • **Hatch/pattern fills:** analytically clip vector hatch strokes to the shape polygon in userspace (0 isolation layers used, crisp at 800%, clean PDF/SVG export; coarsen or fall back to solid tint when screen pitch `< 2 px`).<br>• **Drop shadows:** sharp offset = translucent `FillParams`; soft blurred shadow = CPU-blurred RGBA8 `Node::Image` behind shape (cached).<br>• **>16 stops / repeat-reflect / rare blend modes:** CPU-baked `Node::Image` under `ALPHA_MASK` (respecting `ISOLATE_DEPTH = 4`, §6.2 Rule 3) | **No** |
| 4 | **Transforms, precision, 10%–800% pan/zoom, incremental updates** | Full 2D affine `[f32; 6]` on `FillParams`; `ATRIUM_CORE_FILL_TRANSFORM` (`0x1005`) in-place transform/opacity/clip update; `GroupParams` `f64` composition & uniform scale `1/64..64`; `FillCache` local flattening cache; `KeyAlloc` diffing | Follow the **6 userspace rendering rules** in §6.2 below | **No** *(optional Pergola diffing polish)* |
| 5 | **Rich text, rotated text, connector halo labels, inline editing** | `ATRIUM_TEXT_GLYPH_RUN` (`0x2000`, R8 + color-emoji RGBA8 atlases) + `ATRIUM_TEXT_GLYPH_TURN` (`0x2001`, arbitrary 2×2 rotated glyph runs); `officina-text` + `atrium-slides::frame` + `pergola::text_edit` | Wrap lines in canonical document units (`f64` pt at 100%) so zoom never reflows text; scale via `ATRIUM_TEXT_GLYPH_TURN` during live zoom (guarding `TURN_MIN_DET = 1/4096`, skipping `< 1 px` text) and re-shape at settled zoom. Paint halo `Node::Fill`/`Rect` immediately before `Node::Glyphs` | **No** |
| 6 | **Embedded raster images & SVG/WMF/EMF** | `ATRIUM_CORE_TEXTURE` (`0x1001`) + **`ATRIUM_CORE_TEXTURE_XF`** (`0x100E`, affine + UV sub-rect + opacity + clip, landed in Wave 3 `663ed30c0`), `navigator-svg` (`usvg` → `Fill`), `officina-pict` (WMF/EMF/BMP) | Raw images decode out-of-process via `officina-convert pictures` into a 256 MiB cached RGBA `ImageId` (`<= 4096×4096`); rotated, flipped, UV-cropped, translucent, or viewport-clipped images emit `pergola::Node::ImageXf` directly without CPU pixel resampling (singular transforms skipped; extreme out-of-range fallback via `render_image_clipped`) | **Landed (Wave 3)** |
| 7 | **Interactive editor overlays** (snap grid, rulers, smart guides, handles, ports, marquee, live routing preview) | Interleaved depth-first `ATRIUM_CORE_GROUP` overlay layer on top of page content | Adaptively coarsen grid (skip minor lines when pitch `< 8 px`) and batch into **1–2 `FillParams`** (never burning `MAX_OPS` or `MAX_TILE_SEGMENTS`). Reuse `atrium-slides` selection/guide/marquee patterns + add rotate handle, port markers, live connector preview | **No** |
| 8 | **Vector export & printing** (PDF, SVG, PNG, Prelum) | `officina-pdf`, `folium-content`, `pergola::print` (Prelum), `tiny-skia` + `miniz_oxide` already in tree | Add 3 PDF ops (`J` line cap, `j` line join, `M` miter limit) to `folium-content/src/ops.rs`; add `officina-pdf/src/diagram.rs`, SVG writer, and `tiny-skia` + `miniz_oxide` PNG exporter (using pre-decoded RGBA pictures + `swash`/`PinnedFonts` glyphs — zero image decoders linked) | **No** |

### 6.2 Six userspace rendering rules (respecting Fresco limits)

Fresco enforces explicit per-frame safety ceilings (`MAX_OPS = 65,536` post-cull, `MAX_PATH_SEGMENTS = 65,536`, `MAX_TILE_SEGMENTS = 4,096`, `MAX_FRAME_SEGMENTS = 512K`, `MAX_FRAME_BLOCK_WORDS = 4M`, `FILL_MAX_COORD = 32,768.0`, `ISOLATE_DEPTH = 4`). `atrium-diagram` stays strictly inside every limit by construction:

1. **Compose 2D group affines in `f64` in userspace.** `GroupParams` v1 supports translation and positive uniform scale only (no rotation, skew, or flip). Nested Visio groups compose their full `[f64; 6]` affines in `officina-diagram::draw` before emitting `FillParams` and `GlyphTurnParams`.
2. **Keep `FillParams.points` in bounded local coordinates (`±32,768.0`) + own a dedicated `f64` viewport camera (`10%–800%`).** `fresco-protocol/src/lib.rs:2410` and `fresco-compute/src/fill.rs:35,232` enforce `|coord| <= 32,768.0` on `FillParams.points` (path space, *before* `FillParams.transform`), whereas `FillParams.transform` only requires `is_finite()`. Unlike `atrium-slides/src/render.rs` (which pre-projects window pixels into `FillParams.points` — unsafe at 800% zoom where a 43-inch swimlane pool or connector would exceed `32,768` and be silently dropped by Fresco), `atrium-diagram` keeps `FillParams.points` in bounded local shape coordinates and carries the composed `f64 → f32` shape-to-window affine in `FillParams.transform` (which also unlocks `ATRIUM_CORE_FILL_TRANSFORM` and `FillCache`). Any single giant path, connector, or grid whose local points still exceed `±32,768.0` is clipped or split against an expanded viewport rect before emission. Because `pergola::scroll::Zoom` clamps to `0.25..=5.0` and `pergola/src/widgets/canvas.rs:114` omits `offset_x`, `atrium-diagram` owns its own `f64` camera (`0.10..=8.0`) with spatial frustum culling so off-screen shapes emit zero Fresco nodes.
3. **Never exceed `ISOLATE_DEPTH = 4` for `ALPHA_MASK`.** In `fresco-render-core/src/pack.rs:1125`, an `ALPHA_MASK` group encountered when `at.layers >= 4` is **dropped completely** (its entire masked subtree vanishes). `atrium-diagram` tracks active isolation depth during scene emission: hatch fills are analytically clipped to the shape polygon in userspace (consuming 0 isolation layers), and whenever nested group opacity + masks would reach depth 4, excess group opacities are flattened into leaf alpha or CPU-composited into a bounded cached `Node::Image` so `ALPHA_MASK` never enters at `at.layers >= 4`.
4. **Zero-geometry-reupload drag/rotate + adaptive grid/hatch segment budgets.** Teach `pergola::surface::FrescoSurface` (`pergola/src/surface.rs`) to emit `ATRIUM_CORE_FILL_TRANSFORM` (`0x1005`) when a keyed `Node::Fill` changes only `transform`, `opacity`, or `clip` (or place the active selection in a keyed `Stack` group for a single 40-byte `GROUP` offset update during translation). Adaptively coarsen the snap grid (skip minor lines when screen pitch `< 8 px`, batch visible grid geometry into 1–2 `FillParams`) and coarsen/solid-tint dense hatches when screen pitch `< 2 px` so zoomed-out views never trigger `MAX_TILE_SEGMENTS = 4,096`, `MAX_PATH_SEGMENTS = 65,536`, or `EV_WINDOW_FILLS_DROPPED`.
5. **Zoom-invariant text wrapping & live-zoom glyph scaling.** Compute paragraph line breaks in canonical document units (`f64` pt at 100% zoom) so zooming never reflows lines or causes screen/PDF drift. During active pinch/wheel zoom, scale glyph runs smoothly with `ATRIUM_TEXT_GLYPH_TURN` (guarding `TURN_MIN_DET = 1/4096` and skipping sub-`1 px` text); once zoom settles, re-shape at `font_size * zoom * scale` for razor-sharp hinting.
6. **Viewport-capped CPU raster cache.** Because `ATRIUM_CORE_TEXTURE` is axis-aligned with no UV crop, `atrium-diagram` caches CPU-rotated/cropped RGBA8 `Node::Image` tiles capped to viewport-clipped `<= 4096 × 4096` px inside a shared **256 MB** decoded-picture LRU budget (preventing multi-GB allocations at 800% zoom; matching `atrium-slides`'s 256 MB decoded picture cache, distinct from its 64-entry `CROP_CACHE`), with raw images decoded out-of-process by `officina-convert pictures`.

### 6.3 Fresco v2 follow-ups
- **`ATRIUM_CORE_TEXTURE_XF` (`0x100E`, landed in Wave 3 `663ed30c0` / `26db19378`)**: 2×3 affine + UV sub-rect + straight-alpha opacity + clip on textures (`TextureXfParams`, `pergola::Node::ImageXf`, bit-exact CPU reference & Cranelift Tier-2 SPIR-V GPU parity), eliminating CPU resampling for rotated/cropped/semi-transparent raster images across Diagram, Slides, and Navigator.
- **Bounded separable blur op** in `fresco-compute`: only if soft drop shadows become a hot interactive path (shared with Navigator CSS `box-shadow` and `ScrollView` effects).

### 6.4 Pergola UI layout (Officina D13: toolbar + docks + inspector, not a ribbon)

```text
┌───────────────────────────────────────────────────────────────────────────────────────┐
│ Toolbar: Open | Save | Undo/Redo | Pointer | Connector | Text | Pan | Align/Arrange   │
│          | Route Style | Line Jumps | Layers | Export | Print | Command Palette (Ctrl+K)│
├─────────────────┬───────────────────────────────────────────────────┬─────────────────┤
│ Stencil Dock    │        Ruler (horizontal, drawing scale)          │ Inspector Panel │
│ ┌─────────────┐ ├────┬──────────────────────────────────────────────┤ (contextual)    │
│ │ Search...   │ │ R  │                                              │ • Geometry/Pos  │
│ ├─────────────┤ │ u  │              Vector Canvas                   │   (X,Y,W,H,Rot) │
│ │ ▾ Flowchart │ │ l  │     (10%–800% zoom, pan, snap grid,          │ • Fill & Stroke │
│ │   [Proc]    │ │ e  │      smart guides, 8 resize handles,         │   (color, grad, │
│ │   [Decis]   │ │ r  │      rotate handle, yellow control handles,  │    hatch, dash, │
│ │   [Term]    │ │    │      port indicators, live connector router, │    arrows, cap) │
│ │ ▾ Network   │ │    │      marquee, inline text editing)           │ • Connector     │
│ │ ▾ UML       │ │    │                                              │   (route, jump) │
│ │ + Load .vssx│ │    │                                              │ • Text & Font   │
│ └─────────────┘ │    │                                              │ • Layers        │
│                 │    │                                              │ • Shape Data    │
├─────────────────┴────┴──────────────────────────────────────────────┴─────────────────┤
│ Page Tabs: [Page-1] [Architecture] [+ New Page] [BG: Title Block]                     │
├───────────────────────────────────────────────────────────────────────────────────────┤
│ Status: 100% [-][+] [Fit] | Cursor (4.25 in, 6.50 in) | Scale 1:1 | Import Notes (0)  │
└───────────────────────────────────────────────────────────────────────────────────────┘
```

- **Canvas interactions & hit-testing:**
  - **Pointer tool (`V`):** click/Shift-click/marquee select, drag move with smart alignment & equal-spacing guides, 8 resize handles (Shift locks aspect), top rotate handle (Shift snaps 15°), yellow adjust/control handles (`Control` section / OOXML `adj`), double-click shape or connector to edit text inline (`officina-text` + `FrameEdit`), double-click / `Enter` on a Group to edit subshapes in place, drag from stencil dock onto canvas to instantiate a master, Arrange menu (`Bring to Front`, `Send to Back`, `Forward`, `Backward`, `Group`/`Ungroup`, `Align`/`Distribute`).
  - **Hit-testing rules:** test active selection handles and connection-point ports with highest priority; then walk foreground shapes in reverse z-order, skipping hidden/locked layers and background pages; map pointer coordinates through each shape's inverse composed affine (skipping singular matrices); test 1D connectors and open/thin strokes with screen-space hit slop `max(stroke_width / 2, 5 px / zoom)`; test closed shapes with `NoFill = 1` on their stroked perimeter only (so shapes inside an unfilled frame remain clickable).
  - **Connector tool (`C`):** hover reveals connection-point port rings; drag from port or shape body (dynamic glue) to target port or shape body with live orthogonal/curved obstacle-avoiding routing preview; drag mid-segments to add/adjust manual waypoints.
  - **Pan & Zoom:** Space+drag or middle-drag to pan; wheel/two-finger pan (2D); Ctrl+wheel / pinch / `Ctrl+0` (fit page) / `Ctrl+1` (100%) to zoom smoothly between `10%` and `800%`.
  - **Command Palette (`Ctrl+K`):** fuzzy-searchable access to every menu action, shape insert, layer toggle, alignment/distribution, and stencil switch.

---

## 7. Atrium platform integration

### 7.1 App manifest (`atrium-diagram/atrium.toml`) & `atrium-types` registration

`portcullis/portcullis-toml/src/validate.rs:275` rejects any `[[opens]]` MIME type absent from the signed system table in **`atrium-types/src/lib.rs`** (and validates bundle SVG paths via `portcullis-toml/src/icon.rs`, while `forum-dock` resolves Phosphor icon names from `forum-dock/src/phosphor_names.rs` at render time). Accordingly, D0 registers all 9 diagram MIME types in `atrium-types/src/lib.rs` under **`Family::Document`** (avoiding churn in exhaustive `Family` matches in `mail` and `portcullis-policy` until `org.atrium.diagram` ships as an installed app):

- `application/vnd.atrium.odiagram` (`.odiagram`): mark `Bytes(&[(0, b"OFFICINA"), (10, b"\x04\x00")])`, confirm `Bytes(&[(0, b"OFFICINA-SEALED\0\x01\0\0\0")])`
- `application/vnd.atrium.ostencil` (`.ostencil`): mark `Bytes(&[(0, b"OFFICINA"), (10, b"\x05\x00")])`, confirm `Bytes(&[(0, b"OFFICINA-SEALED\0\x01\0\0\0")])`
- `application/vnd.ms-visio.{drawing,stencil,template}[.macroenabled].main+xml` (`.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.vssm`, `.vstm`): confirm `Bytes(ZIP)`
- `application/vnd.oasis.opendocument.graphics` (`.odg`): mark `Bytes(&[(0, b"PK\x03\x04"), (30, b"mimetypeapplication/vnd.oasis.opendocument.graphics")])`, confirm `Bytes(ZIP)`

Manifest validated by `portcullis/portcullis-toml/tests/app_manifests.rs` alongside `atrium-write`, `atrium-sheets`, and `atrium-slides`:

```toml
# Atrium Diagram — Officina's vector diagramming app (docs/spec/officina-diagram.md).
# Draws through Fresco and receives files only as descriptors from Scrinium or
# portcullisd (opening-files.md §6.2). Reads no folders and has no network.
[app]
id          = "org.atrium.diagram"
name        = "Diagram"
version     = "0.1.0"
entry       = "bin/atrium-diagram"
description = "Create and edit vector diagrams and flowcharts."
icon        = "flow-arrow"

[capabilities]
graphics  = "fresco"
clipboard = true
network   = "none"
embeds    = ["picker", "print"]
open-uri  = true

# Sandboxed foreign-format reader & image decoder worker (officina.md §5.2).
[[workers]]
name   = "convert"
entry  = "bin/officina-convert"
memory = "2G"
cpu    = "2m"

[[opens]]
types = [
    "application/vnd.atrium.odiagram",
    "application/vnd.atrium.ostencil",
    "application/vnd.ms-visio.drawing.main+xml",
    "application/vnd.ms-visio.stencil.main+xml",
    "application/vnd.ms-visio.drawing.macroenabled.main+xml",
    "application/vnd.ms-visio.stencil.macroenabled.main+xml",
    "application/vnd.oasis.opendocument.graphics",
]
mode = "edit"

# Templates open as a new untitled diagram: ordinary Save routes to Save As so
# the template file itself is never overwritten.
[[opens]]
types = [
    "application/vnd.ms-visio.template.main+xml",
    "application/vnd.ms-visio.template.macroenabled.main+xml",
]
mode = "view"
```

*(Uses existing Phosphor icon `"flow-arrow"` from `forum-dock/src/phosphor_names.rs`, or a bundle SVG `"icons/app.svg"` if a custom icon is bundled. If legacy binary `.vsd` import is added post-v1, add `application/vnd.visio` to the `mode = "view"` block.)*

### 7.2 Scrinium, Tabula, Prelum, Monstrator, and Persona Storage
- **Scrinium (Open, Save, Save As, Recent, Versions):** Follow **`atrium-sheets`'s modern Save As flow** ([officina.md](officina.md) §4.2 — NOT `atrium-slides`'s older interim folder-picker flow):
  - Open uses `limen::picker::Filter` and `atrium-open::Channel` to receive descriptors without exposing directory paths.
  - Ordinary Save streams a sealed snapshot back through Limen/Scrinium using the session save grant (atomic staging, `fsync`, collision safety, uid/group ownership preservation, Tessera snapshot generations for Browse Versions).
  - Save As uses `Filter::save(...)` + `ToParent::Published` to publish `.odiagram`, `.vsdx`, `.vssx`, `.odg`, `.svg`, `.pdf`, or `.png` and obtain a fresh save grant.
  - Loading an external `.vssx`/`.ostencil` uses a read-only Scrinium file picker grant.
- **Persona storage at rest (`AGENTS.md` rule):** Autosave journals (`base.<g>.odiagram` + `journal.<g>`), recovery state, and user-imported custom stencils live strictly inside the persona's overlay / recovery volume — never in `/var/db`, `/tmp`, or a shared system service directory.
- **Tabula (Clipboard):** `pergola::clipboard::{copy_formats, paste_format}` gated by Fresco's `current_activation()` press token. Copying selected shapes publishes simultaneously:
  1. `application/vnd.atrium.officina-diagram` (lossless shapes, connectors, ShapeSheet cells, masters, Shape Data for paste within Diagram),
  2. `image/svg+xml` (crisp vector paste into Write, Slides, Sheets, Mail, or external apps),
  3. `image/png` (raster fallback),
  4. `text/plain` (extracted shape labels).
  Pasting external images or SVG runs through the `officina-convert` worker before entering the document.
- **Prelum (Printing) & Export:** `atrium-diagram` generates PDF on a background thread via `officina-pdf/src/diagram.rs` and hands bytes to `pergola::print::Printing` (`PICKER_SLOT` / Limen `print` role, supporting live paper/orientation `Relayout`). Print and export semantics:
  - **100% print scale** equals the page's physical `PageWidth × PageHeight` inches (independent of logical `DrawingScale`, which scales ruler/dimension numbers only).
  - Supports single-page fit, actual scale (100%), and **multi-page poster tiling** with configurable paper margins, clip bounds, overlap margins, and optional cut marks for large architecture/floor-plan diagrams.
  - Omits `Print = 0` layers and `InfiniteLine` construction guides from print, PDF, SVG, and PNG output.
  - Composites referenced `Background` pages behind their foreground pages (aligned at Visio's bottom-left `(0, 0)` origin) and does not emit standalone background pages by default.
- **Monstrator (Links):** Shape hyperlinks (`Hyperlink` section) open via `monstrator` spending the click's activation token (`open-uri = true`).
- **Embedding in Write, Slides, and Sheets (Officina D3):** Intra-suite objects stay **in-process** (never Limen cross-process embeds). Because `officina-diagram` has zero UI dependencies and emits a clean `DrawItem` display list, Write (`officina-text`), Slides (`officina-slides`), and Sheets (`officina-grid`) can embed a `.odiagram` chunk (e.g., `ObjectRef::Diagram` / `ShapeKind::Diagram`) in a follow-up phase and render/print it at full vector fidelity while keeping Tabula SVG/PNG copy-paste working from day one.

---

## 8. Gates and targets

Measured on the dev VM for regression comparisons and on Apple Silicon / R9700 hardware for product numbers (never quoting TCG/translated timings as product numbers):

| Gate | Target |
|---|---|
| Cold/warm start to empty diagram | `< 300 ms` warm |
| Empty document process RSS | `< 40 MB` |
| Open 1,000-shape, 500-connector `.odiagram` | `< 250 ms` to first frame |
| Open 1,000-shape, 500-connector `.vsdx` (through jailed `officina-convert`) | `< 1.5 s` to first frame |
| Live drag of a shape with 20 glued orthogonal connectors | Reroute + frame submit `< 8 ms` (60 Hz smooth, 0 dropped frames) |
| Pan / zoom (`10%–800%`) across a 2,000-shape page | 60 Hz (`≤ 1%` missed frames, `0` stalls `> 100 ms`) |
| Resident Fresco scene ops per window | Bounded under `8,000` ops (well below `MAX_OPS = 65,536`) regardless of total diagram size |
| ShapeSheet incremental recalc | Incremental equals full recalc across 1,000 seeded random edit histories; undo/redo & journal replay byte-exact |
| `.vsdx` / `.vssx` / `.odg` round-trip fidelity | Reopens in Microsoft Visio and LibreOffice Draw without repair prompts; untouched formulas, Shape Data, masters, layers, and inert `.vsdm` VBA preserved byte-for-byte |
| Adversarial & fuzz security gate | `cd officina-convert && cargo run --release --example corpus_diagram -- --adversarial` (zip bombs, DTDs, cyclic StyleSheets/BackPages, degree-99 NURBS, `NaN`/`Inf` cells, truncated XML/OPC, corrupt `.odiagram`): **0 panics, 0 timeouts**, every malformed input cleanly refused |
| Licensing & parser-in-core audit | `python3 scripts/licence-audit.py` reports `0 failing, 0 not checked` on every new/modified crate; shipped `atrium-diagram` binary contains zero `quick-xml`, `roxmltree`, `usvg`, `navigator-svg`, or `navigator-image` symbols |
| Cross-build & FreeBSD 16 `arm64` HVF VM gate | `cargo build --release --target aarch64-unknown-freebsd` clean; `scripts/diagram-vm-check.sh` (sourcing `scripts/lib/gate.sh`) passes 100% of compiled guest tests, jailed `officina-convert` Capsicum checks, and headless `frescod` screenshot smoke check on a disposable Vaahana `arm64` HVF VM (`~/atrium-vm/vaahana-arm64/base.raw`, `cp -c`, `/private/tmp/vaahana-mac-heavy.lock`, clean `shutdown -p now` + `scripts/disposable-vm-cleanup.py`) |

---

## 9. Build order

| Phase | Work | Gate |
|---|---|---|
| **D0** | Spec review & sign-off on §10 decisions; cross-link in `docs/spec/officina.md` §18 (remove Visio-equivalent diagramming from non-scope) and `docs/NAMING.md` (add `atrium-diagram`); reserve `DocKind::{Diagram=4, Stencil=5}` in `officina-core/src/container.rs`; register the 9 diagram MIME types in `atrium-types/src/lib.rs`; extract shared `officina-convert/src/opc.rs` | Decisions in §10 agreed; existing `officina-core`, `atrium-types`, `portcullis-toml`, and `officina-convert` host tests green |
| **D1** | **`officina-diagram` core engine (headless):** document/page/layer/master/stencil/shape/connector model; curve lowering (all Visio geometry row types → cubics); ShapeSheet cell graph + core formula evaluator + unit system; undoable `DiagramOp`; `.odiagram`/`.ostencil` native codec + crash-recovery journal; `DrawItem` display list | Host unit + property tests (1,000 random edit/undo/journal/recalc seeds); fuzzed native reader (0 panics); `licence-audit.py` clean |
| **D2** | **Connectors, glue, routing, containers & built-in stencils:** static & dynamic glue (`<Connects>`); orthogonal obstacle-avoiding A*, straight, curved, and self-loop routing; live rerouting; line jumps/bridges; Visio arrowheads `1..45` with shaft trimming; containers, lists/swimlanes, callouts; Shape Data & fields; 7 built-in clean-room stencil packs | Routing correctness & obstacle-avoidance suite; 20-connector live drag benchmark `< 8 ms`; SVG visual inspection of all 45 arrowheads, line jumps, and stencil packs |
| **D3** | **`.vsdx` / `.vssx` / `.vstx` / `.vsdm` / `.vssm` / `.vstm` jailed converter (`officina-convert`):** hardened `vsdx::read` (Capsicum worker, `NsReader`) + `vsdx::write` (in-process); master/subshape/style inheritance + `Del="1"` + `F="Inh"`; opaque round-trip preservation (cells, sections, per-part `OPAQUE_VSDX` chunks for `.vsdm` VBA, OLE embeddings, external data); structured `Report` fidelity notes | `corpus_diagram --adversarial` (0 panics, 0 timeouts); `.vsdx`/`.vssx`/`.vsdm` round-trip exactness tests; external validation against real Visio fixtures |
| **D4** | **`atrium-diagram` Pergola app + PDF/SVG/PNG export & Prelum print:** `f64`-camera canvas (`10%–800%` zoom, bounded local `FillParams.points`, `ISOLATE_DEPTH` tracking), rulers, adaptively coarsened batched snap grid, smart guides, resize/rotate/control handles, port rings, live connector preview, inline text editing, in-group editing, stencil dock, page tabs, layer panel, right-hand inspector, command palette; `atrium.toml` + `app_manifests.rs`; Scrinium modern Save As, Tabula clipboard (with ID/glue re-binding & bundled masters), Monstrator links; `officina-pdf/src/diagram.rs` + `folium-content` `J`/`j`/`M` ops + SVG/PNG export; optional Pergola `ATRIUM_CORE_FILL_TRANSFORM` diffing | Headless UI tests driving `atrium-diagram` `App` + `pergola::event::Event` via `App::tick()`/`NodeDelta` without `frescod` (with `local-decode` feature for tests/benchmarks, matching `atrium-slides`/`atrium-sheets`); `aarch64-unknown-freebsd` release cross-build; parser-in-core symbol check; disposable FreeBSD 16 `arm64` HVF Vaahana VM gate (`scripts/diagram-vm-check.sh`) with live `frescod` screenshot & jailed `officina-convert` check |
| **D5** | **`.odg` & `.svg` interchange + Data Graphics:** `odg::{read,write}` (updating `launch.rs` ODF crypto) + bounded `svg::read` in jailed `officina-convert`; native Data Graphics (Color-by-Value, Text Callout, Data Bar, Icon Set); large-diagram stress polish | `.odg` round-trip vs LibreOffice Draw; SVG import/export adversarial tests (incl. `<use>` expansion caps); 1,000-shape / 500-connector scale & 60 Hz pan/zoom VM gate |
| **D6** | **Suite embedding & polish:** in-process `.odiagram` embedding in `atrium-write` (`officina-text`) and `atrium-slides` (`officina-slides`); optional Fresco v2 `ATRIUM_CORE_TEXTURE_XF`; evaluate post-v1 `.vdx` / legacy `.vsd` import | Write & Slides embedded-diagram render + PDF print tests; cross-app Tabula copy/paste gate |

### 9.1 As built (2026-12-02)

All six build phases (**D0–D6**) landed cleanly on `main`:

- **D0 (`a05b141fc`):** `DocKind::{Diagram = 4, Stencil = 5}` in `officina-core`, 9 diagram MIME types in `atrium-types`, shared bounded `officina-convert/src/opc.rs`, `folium-content` `Op::{LineCap, LineJoin, MiterLimit}`, and Pergola `ATRIUM_CORE_FILL_TRANSFORM` fast path + canvas hit-test polish.
- **D1 (`235fa3d8e`):** Headless `officina-diagram` engine (`model`, `units`, `geom`, `shapesheet`, `ops`, `journal`, `native`, `draw`, `svg`, feature-gated `png`), with zero XML parsers, zero image decoders, zero `unsafe`, and 1,000-seed randomized undo/journal/recalc property tests + adversarial native container fuzzing.
- **D2 (`ebc3ccf73`):** Static & dynamic `<Connects>` glue, spatial-windowed Hanan/visibility-grid orthogonal A* obstacle-avoiding router (`MAX_ROUTE_EXPANSIONS = 4_096`), self-loops, curved/straight/tree modes, manual waypoints, X-axis sweep-line line jumps (`MAX_SWEEP_SEGMENTS` / `MAX_SWEEP_PAIR_CHECKS` capped), 45 Visio arrowheads + 24 dash patterns, containers/lists/swimlanes/callouts/Data Graphics, and 7 clean-room built-in stencil packs. Release 20-connector live reroute median: **0.348 ms** (`< 8 ms` target).
- **D3 (`80e41be8c`):** Jailed `[MS-VSDX]` reader/writer (`.vsdx`, `.vssx`, `.vstx`, `.vsdm`, `.vssm`, `.vstm`) in `officina-convert/src/vsdx/` with byte-for-byte inert `.vsdm` VBA preservation (`CHUNK_OPAQUE_VSDX`), structured `Report` notes, and `examples/corpus_diagram.rs` adversarial suite.
- **D4a (`d1a432252`), D4b (`b73807f7a`), & Wave 3 wiring (`22c4e2475`, `d0578b4b2`):** Streaming PDF 1.7 export & multi-sheet poster tiling (`officina-pdf/src/diagram.rs`), Pergola `atrium-diagram` app + `atrium.toml` manifest + `portcullis-toml` test, Tabula multi-format clipboard, Scrinium Save As, Prelum printing, in-process `.vsdx`/`.vssx`/`.vstx`/`.vsdm`/`.odg` export (with OOXML/ODF encryption when protected), and `for_print: true` filtering on embedded diagrams.
- **D5 (`72eb0e680`):** Jailed ODF 1.3 `.odg` read/write (with `launch.rs` ODF encryption dispatch) and hardened clean-room `quick-xml` SVG importer (`<use>` depth `<= 16`, expansion `<= 10_000`, DTD/`<script>`/`<foreignObject>`/external `href` blocked), extending `corpus_diagram --adversarial` to **26/26** passing in both debug and release.
- **D6 (`9a9a8b7b9`):** In-process `.odiagram` vector embedding in `officina-slides`/`atrium-slides` (`ShapeKind::Diagram`) and `officina-text`/`officina-pdf`/`atrium-write` (`DiagramData` + `DIAGRAM = 21` chunk + `install_diagram_renderer`).
- **Verification & VM gate (`c8a647fb5`, `d52dd4ebb`):**
  - Host test totals: `officina-diagram` **26/26** (across `--features png`, default, `--no-default-features`), `officina-convert` **85/85** lib + **26/26** `corpus_diagram --adversarial` (debug & release), `officina-pdf` **32/32**, `officina-slides` **18/18**, `officina-text` **115/115**, `atrium-diagram` **14/14** (default & `--features local-decode`), `atrium-slides` **38/38**, `atrium-write` **54/54**, `portcullis-toml` **49/49**.
  - Licensing & parser-in-core audit: `scripts/licence-audit.py --offline` reported `0 failing, 0 not checked` on every touched crate; `cargo tree --offline -e normal` and demangled `llvm-nm -C` + `strings -a` (positive-controlled on `officina-convert`) confirmed zero `quick_xml`, `roxmltree`, `usvg`, `navigator_svg`, or `navigator_image` symbols in release `atrium-diagram`.
  - FreeBSD 16.0-CURRENT `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`): **17/17 ok, 0 failed** — Capsicum-sandboxed `officina-convert` passed on `.vsdx`, `.vssx`, `.vsdm` (inert VBA preserved + `inert` report), `.odg`, and `.svg`; adversarial zip bomb, XML DTD, and SVG `<use>` billion-laughs cleanly refused; guest `officina-diagram` binaries passed (`11/11`, `6/6`, `9/9`); headless `frescod` + `atrium-diagram` rendered a verified non-blank `1280×720` PNG screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`); clean PSCI `SYSTEM_OFF` poweroff and zero leftover disposable `.raw` disks.

### 9.2 Wave 2 as built (2026-12-02)

Four parallel Wave 2 tracks (`a808d4875`..`a1cbe6af2`) expanded scale, Visio interchange, interactive UX, and cross-app clipboard paste:

- **Scale engine & PDF EvenOdd clip (`a808d4875`):** Bounded flat-BVH `PageSpatialIndex` (`officina-diagram/src/spatial.rs`, `build_for_doc` resolving Master/StyleSheet inheritance bounds, hidden/locked Group parity, `ShapeKind::Foreign` fallback), viewport-culled `draw_page_in_viewport` with background & crossing-connector line-jump preservation, O(log N) `Page::shape` binary search, O(N) obstacle collection, `tests/scale_bench.rs` (`35/35` across `--features png` & `--no-default-features`), `folium-content` `Op::ClipEvenOdd` (`W* n`, `3/3`), and `officina-pdf/src/diagram.rs` EvenOdd gradient clipping verified via `folium-render` (`33/33`, `--no-default-features --lib` `21/21`).
- **Tabula cross-app live vector paste (`fa56356f9`):** Bounded `application/vnd.atrium.officina-diagram` Tabula clipboard decoding (accepting both `atrium-diagram` `ClipboardBundle` selection slices with tight-fit cropping and raw `.odiagram` containers, exponential group-DAG visit cap `MAX_SHAPES_PER_PAGE`, pre-allocation PNG bounds) wired into `atrium-write` (`59/59`) and `atrium-slides` (`42/42`) with vector rendering, PDF export, undo, and zero forbidden XML/image parsers.
- **Jailed `.vdx` importer & DrawingML `.vsdx` interop (`d2b1f6f9e`):** Registered `.vdx` (`application/vnd.visio.xml`) in `atrium-types` (`11/11`); added hardened clean-room Visio 2003–2010 DatadiagramML `vdx::read` (`officina-convert/src/vdx/`, streaming `<VBProjectData>` discard + `Kind::Inert` notes, bounded base64 `<ForeignData>` normalized via `raster::normalize`, O(N) duplicate ID cursor, full §4.3 bounds); upgraded `vsdx::read` with DrawingML `themeN.xml` (`clrScheme`/`fontScheme`/`THEMEVAL`/`TINT`/`SHADE`), `<Section N="Control">` waypoints, and `_WALKGLUE`/`PAR(PNT(...))` connect synthesis; expanded `corpus_diagram --adversarial` to **41/41** (release 1k-shape `.vsdx` read `58.3 ms` / `+odiagram` `62.2 ms`, `< 1.5 s` target; `officina-convert --lib` `90/90`).
- **Interactive UX, 2k-shape viewport caching, JPEG PDF pass-through & Wave 2 VM gate (`a1cbe6af2`):** Upgraded `atrium-diagram` (`23/23` default & `--features local-decode`) with bottom Page Tabs (`[BG]` badge, `+`, inline Rename, Duplicate, Delete+undo, Link BG) & Status Bar (zoom `%`, Grid/Snap toggles, shape/selection counts), full contextual Inspector (curated Fill/Stroke swatches, Fill style & Dash & Visio `0..45` Begin/End arrow cyclers, Geometry nudges/`-15°`/`+15°`/Flip, Connector Routing + Clear Manual Waypoints, inline Shape Data CRUD, collapsible ShapeSheet formula editor drawer with atomic undo), Shift-15° rotate & connector waypoint/endpoint handles + magnetic port/dynamic-glue glow rings, dimmed in-group edit backdrop + breadcrumb, `DisplayListCache` keeping 2,000-shape pan/zoom (`10%..=800%`) strictly `< 8,000` resident ops (`FILL_MAX_COORD`, `ISOLATE_DEPTH <= 3`), verbatim JPEG `MediaPayload::Encoded` -> `/DCTDecode` PDF pass-through, and `.vdx` (`mode = "view"`) manifest (`portcullis-toml` `49/49`).
- **Wave 2 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **19/19 ok, 0 failed** (full build, no `--skip-build`) — parser-in-core audit clean; Capsicum `officina-convert` passed on `.vsdx`, `.vssx`, `.vsdm` (`+ note\tinert`), `.vdx` (`+ note\tinert`), `.odg`, `.svg`; 3 adversarial inputs refused (`rc=1`); native FreeBSD 16 `arm64` HVF `officina-diagram` suites passed (`unit` `16/16`, `d1` `6/6`, `d2` `9/9`, release **`scale_bench` `4/4`**: 1k-shape cold open **`116.01 ms`** `< 250 ms`, 2k-shape 30-frame pan/zoom **`0.960 ms`** median `< 8 ms` / `100%` `130` items `<< 8,000` / 200-pt hit-test **`764.6×`** faster with exact parity, 20-connector live reroute **`2.353 ms`** `< 8 ms`); verified visually inspected `1280×720` Wave 2 screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, `>= 16` distinct colors, Swimlane, linear gradients, `[BG] TitleBlock`, crossing connectors with arc line jump, curved Bézier connector); clean PSCI `SYSTEM_OFF` poweroff and zero leftover `.raw` disks.

### 9.3 Wave 3 as built (2026-12-02)

Five Wave 3 commits (`32d0470e8`..`26db19378`) landed clean-room legacy `.vsd` binary import, automatic diagram layout, `atrium-sheets` suite embedding, native Fresco `ATRIUM_CORE_TEXTURE_XF` raster transforms, global `2^32` group-DAG protection, and responsive `1280×720` chrome:

- **Automatic layout & arrange engine (`32d0470e8`):** Added bounded, deterministic `officina-diagram/src/layout.rs` (`MAX_LAYOUT_SHAPES = 4,096`, `MAX_LAYOUT_EDGES = 16,384`, `MAX_BARYCENTER_SWEEPS = 16`, `MAX_FORCE_ITERATIONS = 120`, zero `NaN`s) implementing Sugiyama hierarchical layered layout (all 4 directions: `TopToBottom`, `LeftToRight`, `BottomToTop`, `RightToLeft`), Reingold-Tilford compact `Tree` / org-chart layout across multi-root forests, and seeded Fruchterman-Reingold `Network` force-directed layout with overlap separation, plus `align_shapes_ops`, `distribute_shapes_ops`, `match_size_ops`, and `fit_page_to_content_ops` — all returning single atomic undoable/journaled `Vec<DiagramOp>` transactions with container auto-resize and glued connector rerouting (`tests/layout_tests.rs` `16/16`, `officina-diagram` `51/51` -> `52/52` after `draw.rs` DAG test).
- **Clean-room jailed OLE2 binary `.vsd` importer (`ca20914d0`):** Registered `.vsd` (`application/vnd.visio`) in `atrium-types`; added hardened clean-room Visio v6 & v11 OLE2 CFB reader (`officina-convert/src/vsd/`, bounded 4096-byte ring-buffer LZSS decompressor with expansion-ratio bomb guard, trailer pointer-chain cycle guard, UTF-16LE / ANSI text + `CharIX`/`ParaIX`, geometry, connects, layers, properties, `SummaryInformation`, `Kind::Inert` notes for VBA storages & embedded OLE objects, zero silent drops) and expanded `corpus_diagram --adversarial` to **50/50**.
- **In-process `.odiagram` embedding in Sheets (`dd813f938`):** Completed all three Officina siblings (Write, Slides, Sheets) by adding embedded `.odiagram` vector rendering (`officina-grid` + `atrium-sheets`), PDF vector export (`officina-pdf`), and Tabula `application/vnd.atrium.officina-diagram` live vector paste into `atrium-sheets` with zero XML/image parsers linked.
- **Shared Fresco v2 `ATRIUM_CORE_TEXTURE_XF = 0x100E` & `pergola::Node::ImageXf` (`663ed30c0`):** Added wire-validated 2×3 affine + UV sub-rect + straight-alpha opacity + clip textured quads (`fresco-protocol` `26/26`, `fresco-scene-server` `120/120`, `fresco-render-core` `32/32`, `fresco-compute` CPU reference + `raster.comp` SPIR-V bit-exact Cranelift Tier-2 parity + all 37 fuzz coverage branches, `fresco-client` `3/3`, `pergola` `253/253`).
- **Wave 3 integration, global `2^32` DAG guard & `1280×720` chrome (`26db19378`):** Threaded global `remaining_visits` (`MAX_SHAPES_PER_PAGE`) + `remaining_jump_visits` + per-page `visited` through `officina-diagram/src/draw.rs` (including `back_page` chains and line-jump collection, verified `< 50 ms` on a 32-level doubling group DAG, `officina-diagram` `52/52` across `--features png` & `--no-default-features`); wired all 6 Auto-Layout modes, Align/Distribute, Match-Size, and Fit-Page-to-Content into `atrium-diagram` (`doc`, `app`, `palette`, `inspector`) as single undoable transactions; wired `.vsd` (`application/vnd.visio`, `mode = "view"`, Save -> Save As) into `atrium-diagram` and `portcullis-toml` (`49/49`); wired native `pergola::Node::ImageXf` with cached raw `ImageId` reuse, single-image `PushGroup` opacity folding, singular-matrix skip, and 1×/2× HiDPI wire validation into `atrium-diagram/src/{decode,render}.rs`; set initial window size to `1280×720` with clamped bottom Page Tabs & Status Bar (`atrium-diagram` `26/26` default & `--features local-decode`, `cargo tree --offline -e normal` clean of forbidden parsers, `licence-audit.py` `0` failing).
- **Wave 3 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **21/21 ok, 0 failed** (full cross-build, no `--skip-build`) — parser-in-core audit clean; Capsicum `officina-convert` passed on all 7 formats including **`.vsd` v11 LZSS OLE2 -> `4f46464943494e4100000400` + `note\tinert\t1\tVBA macros in VSD (dropped and never executed)`**; all 3 adversarial attacks refused (`rc=1`); native FreeBSD 16 `arm64` HVF `officina-diagram` suites passed (`unit` `17/17`, `d1_tests` `6/6`, `d2_tests` `9/9`, **`layout_tests` `16/16`** in `1.90 s`, release `scale_bench` `4/4`: 1k-shape cold open `116.56 ms` `< 250 ms`, 2k-shape pan/zoom `0.977 ms` median `< 8 ms` / `713.0×` hit-test, 20-connector live reroute `2.108 ms` `< 8 ms`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, 174,145 B, `>= 16` colors) confirming 100% visible bottom **Page Tabs** (`Architecture`, `[BG] TitleBlock`, `+`) & **Status Bar** (`67%`, `Grid: On`, `Snap: On`), **rotated (20°) translucent PNG badge** rendered natively via `ATRIUM_CORE_TEXTURE_XF`, Auto-Layout toolbar & inspector, gradients, connectors, arc line jump, and `[BG] TitleBlock`; clean PSCI `SYSTEM_OFF` poweroff and zero leftover disposable `.raw` disks.

### 9.4 Wave 4 as built (2026-12-02)

Four parallel Wave 4 commits (`3f1817f92`..`2944283f4`) completed native `Node::ImageXf` adoption in Slides, live `<fld>` evaluation + extended ShapeSheet functions + Diagrams-as-Code import/export (Mermaid `.mmd` & Graphviz `.dot`), Visio QuickStyle theme-matrix color resolution, Visio power-authoring UX, and the 24-check FreeBSD 16 `arm64` HVF VM gate:

- **Native Fresco `Node::ImageXf` in Slides (`3f1817f92`):** Adopted `ATRIUM_CORE_TEXTURE_XF` (`pergola::Node::ImageXf`) in `atrium-slides/src/render.rs` with 2×3 affine decomposition, UV sub-rect cropping, opacity folding (`nodes_with_opacity`), singular/non-finite skip guards, and 1×/2× HiDPI wire validation (`atrium-slides` **45/45**: 43 unit + 2 `protected_open`, default & `--features local-decode`, `cargo tree --offline -e normal` clean of forbidden parsers, `licence-audit.py` `0` failing).
- **Live `<fld>` text fields, extended ShapeSheet functions, and Mermaid/DOT serializers (`154a385ce`):** Added live `<fld>` evaluation (`resolve_shape_fields`, `resolve_shape_fields_in_context` in `officina-diagram/src/{shapesheet,draw}.rs`) resolving `PageNumber`/`NumberOfPages`/`PageCount` (1-based foreground index), `PageName`, `DocumentTitle`, `Prop.*` (name/label + master fallback), `User.*`, and geometry cells—including background title blocks reflecting the foreground page—strictly bounded by `MAX_TEXT_PER_SHAPE` and `MAX_FIELDS_PER_SHAPE` with UTF-8 char-boundary truncation and first-wins field lookup. Extended the ShapeSheet evaluator with `THEMEVAL`, `THEMEGUARD`, `RGB`, `HSL` (Visio `0..255`/`0..240`/`0..240`), `TINT`, `SHADE`, `PNT`/`PNTX`/`PNTY`, `PAR`/`LOC`/`LOCTOPAR`/`PARTOLOC`/`LOCTOLOC`/`PARTOPAR`, `PAGENAME`, `DOCUMENTTITLE`, and `FORMAT` (all depth/length/cycle/fuel/finiteness guarded). Added deterministic, bounded (`MAX_CODE_EXPORT_BYTES = 16 MiB`), escaped Diagrams-as-Code serializers `officina-diagram/src/code_export.rs` (`export_page_mermaid`, `export_page_dot`) with nested subgraphs/clusters, shape hints, live `<fld>` labels, and glued connector arrow/dash/weight fidelity (`officina-diagram` **62/62** across `--features png`, default, and `--no-default-features`; release `scale_bench` `4/4` in `0.20 s`).
- **Jailed Mermaid `.mmd` & Graphviz `.dot` importers, Visio QuickStyle theme matrix, and 62-case adversarial corpus (`d440aa7c6`):** Registered `text/vnd.mermaid` (`.mmd`) and `text/vnd.graphviz` (`.dot`) in `atrium-types` (`11/11`); added bounded clean-room `officina-convert/src/{mermaid,dot}/` importers (`MAX_INPUT_BYTES = 8 MiB`, `MAX_TOKENS = 200_000`, `MAX_NODES = 4_096`, `MAX_EDGES = 16_384`, `MAX_SUBGRAPH_DEPTH = 32`, `MAX_ATTRS_PER_LIST = 256`, UTF-8 char-wise escape decoding, bounded O(N) label/edge scanning, `auto_layout_ops` + `fit_page_to_content_ops`) dispatched in Capsicum-sandboxed `officina-convert` (`mmd`/`dot`); added Visio 2013+ QuickStyle theme-matrix color resolution (`QuickStyleFillColor`/`LineColor`/`FontColor`/`ShadowColor`, `QuickStyleFillMatrix`/`LineMatrix`) against DrawingML `theme1.xml` in `vsdx/read.rs` preserving raw cells verbatim on round-trip; expanded `corpus_diagram --adversarial` to **62/62** passing in both debug and release (`officina-convert --lib` `100/100`, `--no-default-features --lib` clean with zero XML/image parsers, `licence-audit.py` `0` failing).
- **Power Authoring UX, `.mmd`/`.dot` dispatch & 24-check VM gate (`2944283f4`):** Added Smart Find & Replace (`atrium-diagram/src/find.rs`, `Cmd+F` across shape text, Shape Data key/label/value, and Layer names for active page or all pages; UTF-8 char-boundary-safe replacement enforcing `MAX_TEXT_PER_SHAPE` including trailing field runs; canvas highlights, Next/Prev auto-centering + page switch, atomic single-undo multi-page Replace All); double-click 1D connector inline halo labeling (`frame.rs`, `CONNECTOR_HALO_WHITE` `text_bkgnd` + centered polyline-midpoint `TextTransform`, atomic undo + `Escape` cancel); Select-mode port-ring hover & drag-to-connect spawning an orthogonal glued 1D connector in one undoable transaction (`Escape` cancel); Format Painter (`Cmd+Shift+C` / `Cmd+Shift+V` + toolbar `Paint` toggle copying Fill, Stroke/Dash/Arrows, Shadow, Opacity, `text_bkgnd`, and base `CharStyle` in one atomic undo); toggleable bottom-right Canvas Mini-map (`M` / Status Bar `Map: On/Off`, capped at `MINIMAP_MAX_SHAPES = 96` / `< 120` lightweight ops, non-finite guards, smooth click/drag camera panning); `.mmd`/`.dot` manifest (`mode = "view"`, import-only Save -> Save As `.odiagram`) + explicit Mermaid/DOT code export (`atrium-diagram` **35/35**: 3 lib + 32 headless UI tests passing in both default and `--features local-decode`, `portcullis-toml` **49/49**, `cargo tree --offline -e normal` clean of forbidden parsers, `licence-audit.py` `0` failing).
- **Wave 4 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **24/24 ok, 0 failed** (full cross-build, no `--skip-build`) — parser-in-core audit clean; **9/9** Capsicum `officina-convert` round-trips including **`mmd`** and **`dot`** (`4f46464943494e4100000400` + `^done$`); **3/3** adversarial refusals; **6/6** native FreeBSD 16 `arm64` HVF `officina-diagram` suites (**62/62** tests: `unit` `19/19`, `d1` `6/6`, `d2` `9/9`, `layout` `16/16`, **`fields_code` `8/8`**, release `scale_bench` `4/4`: 1k-shape cold open `116.00 ms` `< 250 ms`, 2k-shape pan/zoom `0.987 ms` median `< 8 ms` / `731.3×` hit-test, 20-connector live reroute `2.245 ms` `< 8 ms`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, 179,045 B, `>= 16` colors) confirming unobstructed bottom-left live `<fld>` Title Block (`Architecture — Page 1/1`), tinted violet Visio `QuickStyle Theme` shape resolved from `theme1.xml`, 20°-rotated translucent PNG badge via `ATRIUM_CORE_TEXTURE_XF`, Swimlane, gradients, crossing connectors with arc line jump, curved connector, unobstructed bottom-right **Canvas Mini-map**, toolbar `Paint`/`Find`/`Cmd+K`, and bottom **Page Tabs** + **Status Bar** (`Map: On`); clean PSCI `SYSTEM_OFF` poweroff and zero leftover disposable `.raw` disks.

### 9.5 Wave 5 as built (2026-12-02)

Four Wave 5 commits (`5459c98fe`..`0e1d5e96e`) completed native `ATRIUM_CORE_TEXTURE_XF` (`Node::ImageXf`) adoption across Write and Sheets, 2D planar Boolean operations, freehand cubic Bézier fitting and interactive vertex/handle editing, live architectural Dimension Lines, 9 built-in stencil packs (`Floor Plan & Architecture` + `UI Wireframe & Mobile`), jailed bidirectional `.drawio` (`mxfile`) interchange, full Layer CRUD UI, and the 26-check FreeBSD 16 `arm64` HVF VM gate:

- **Native Fresco `Node::ImageXf` in Write & Sheets, Write embedded diagram images, and `GridFloat` shift fix (`5459c98fe`):** Adopted `ATRIUM_CORE_TEXTURE_XF` (`pergola::Node::ImageXf`) across `atrium-write`, `atrium-sheets`, `pergola-richtext`, `officina-text`, `officina-pdf`, and `pergola` (finishing suite-wide `ImageXf` adoption alongside Diagram and Slides), enabled embedded raster image rendering inside `.odiagram` objects in Write, and fixed `GridFloat` `shift` behavior cleanly.
- **Jailed `.drawio` (`mxfile`) reader/writer and 73-case adversarial corpus (`e8707179f`):** Registered `application/vnd.jgraph.mxfile` (`.drawio`) in `atrium-types`; added clean-room jailed Capsicum `officina-convert/src/drawio/read.rs` (handling both uncompressed `<mxGraphModel>` and compressed `base64 -> raw inflate -> percent-decode` multi-page `<diagram>` payloads with `MAX_DRAWIO_INPUT_BYTES`, `MAX_DRAWIO_MODEL_BYTES`, `MAX_INFLATE_RATIO = 1_000`, `MAX_STYLE_BYTES`, `MAX_STYLE_ENTRIES`, `MAX_WAYPOINTS`, `MAX_COORD_PX` hostile bounds) and zero-parser in-process `officina-convert/src/drawio/write.rs` (compiles with `--no-default-features`); expanded `corpus_diagram --adversarial` to **73/73** passing in both debug and release (`officina-convert --lib` **103/103**).
- **2D Boolean ops, freehand Bézier/vertex editing, live Dimension Lines, and Floor Plan + UI Wireframe stencil packs (`ebcbec547`):** Added clean-room bounded planar-subdivision 2D Boolean engine `officina-diagram/src/boolean.rs` (`Union`, `Subtract`, `Intersect`, `Exclude`, `Fragment` with `MAX_BOOL_SHAPES`, `MAX_BOOL_VERTICES`, `MAX_BOOL_INTERSECTIONS`, `MAX_BOOL_PAIR_CHECKS`, `MAX_BOOL_FRAGMENTS`, single atomic undoable `Vec<DiagramOp>`); Ramer-Douglas-Peucker + Philip Schneider least-squares cubic Bézier fitter & interactive vertex/control-handle path editor `officina-diagram/src/path_edit.rs` (`fit_freehand_to_shape_ops`, `extract_editable_vertices`, `move_vertex_ops`, `insert_vertex_ops`, `delete_vertex_ops`); live 1D Visio-compatible architectural Dimension Lines `officina-diagram/src/dimension.rs` (`DimensionKind::{Horizontal, Vertical, Aligned}`, `DimensionUnit::{AutoPageScale, Inches, FeetInches, Millimeters, Centimeters, Meters}`, `DIMFORMAT(...)` `<fld>` formula, double arrows, extension ticks, `sync_dimension_geometry`); and Packs 8 & 9 (`Floor Plan & Architecture` + `UI Wireframe & Mobile`, bringing built-in packs to 9) in `officina-diagram/src/stencils.rs` (`officina-diagram` **71/71**, incl. `pro_vector_tests` **9/9**).
- **Pro vector UX, Layer CRUD, 9 stencil packs, `.drawio` edit, and 26-check VM gate (`0e1d5e96e`):** Wired all 5 Boolean operations into `atrium-diagram` (`doc`, `app`, contextual Inspector `BOOLEAN OPS` when 2+ shapes selected, Command Palette) as single undoable transactions; wired `Tool::Pen` (`P` / toolbar `Pen`, bounded `<= 512`-segment live polyline preview, smooth cubic Bézier fit on `PointerUp`, `Escape` cancel), `Tool::VertexEdit` (`V` / toolbar `Vert` / Palette, anchor diamonds + Bézier handle circles & tangent arms, `LivePreview` drag/Esc/commit, `Delete` active vertex, Shift+click edge insert), `Tool::Dimension` (`D` / toolbar `Dim` / Palette, live scaled drag preview + `Begin`/`End` anchor handle drag + post-reroute `sync_dimension_geometry` + Pack 8 `Dimension Line` master sync), full left-dock Layer CRUD (Add, inline Rename, atomic Delete stripping shape memberships, Visible/Lock/Print/Active/Color-Override toggles, all undoable/journaled), all 9 stencil packs, and `Format::Drawio` (`application/vnd.jgraph.mxfile`, `mode = "edit"`, jailed `"drawio"` import + in-process `drawio::write` + `Cmd::ExportDrawio`) in `atrium-diagram/atrium.toml` and `portcullis-toml` (`atrium-diagram` **41/41**: 3 lib + 38 headless UI tests passing in default & `--features local-decode`, `portcullis-toml` **49/49**, `cargo tree --offline -e normal` clean of forbidden parsers, `licence-audit.py` `0` failing).
- **Wave 5 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **26/26 ok, 0 failed** (full cross-build, no `--skip-build`) — parser-in-core audit clean; **10/10** Capsicum `officina-convert` round-trips including compressed 2-page **`drawio`** (`4f46464943494e4100000400` + `^done$`); **3/3** adversarial refusals; **7/7** native FreeBSD 16 `arm64` HVF `officina-diagram` suites (**71/71** tests: `unit` `19/19`, `d1` `6/6`, `d2` `9/9`, `layout` `16/16`, `fields_code` `8/8`, **`pro_vector_tests` `9/9`** in `0.42 s`, release `scale_bench` `4/4`: 1k-shape cold open `116.53 ms` `< 250 ms`, 2k-shape pan/zoom `0.951 ms` median `< 8 ms` / `801.8×` hit-test, 20-connector live reroute `2.304 ms` `< 8 ms`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, `188,153 B`, `ALIVE=1 PANICKED=0`) confirming toolbar `Pen`/`Dim`/`Vert`, all **9** stencil packs (`Floor Plan & Architecture` + `UI Wireframe & Mobile`), live **`SwimlaneWidthDim`** architectural dimension line above the Swimlane reading **`7.50 in`** (live `DIMFORMAT(...)` `<fld>`, double arrows, extension ticks, white halo), live **`Architecture — Page 1/1`** `<fld>` title block, `QuickStyle Theme` purple box, 20°-rotated translucent PNG via `ATRIUM_CORE_TEXTURE_XF`, gradients, crossing connectors with arc line jump + curved diamond connector, Canvas Mini-map, and bottom Page Tabs + Status Bar; clean PSCI `SYSTEM_OFF` poweroff and zero leftover disposable `.raw` disks.

### 9.6 Wave 6 as built (2026-12-02)

Three Wave 6 commits (`3513337b2`..`82d87908f`) completed curated DrawingML themes, live Data Graphics lowering and Inspector controls, automatic Visio connector split-insert on shape drop, lossless `.vsdx` round-trip of themes/fields/dimensions/connections/hyperlinks/Data Graphics/structure relationships, compressed `.drawio` export, an 84-case cross-format & adversarial interop matrix, and the 27-check FreeBSD 16 `arm64` HVF VM gate:

- **6 DrawingML themes, live Data Graphics lowering/helpers, and Visio connector split-insert (`3513337b2`):** Added `officina-diagram/src/themes.rs` with 6 clean-room curated `ThemePreset`s (`Atrium Classic`, `Nordic Slate`, `Terracotta Warm`, `Blueprint Technical`, `Forest Editorial`, `High-Contrast Monochrome`), `builtin_themes()`, and `apply_theme_ops()` backed by atomic undoable/journaled `DiagramOp::SetTheme` (recalculating `THEMEVAL`/`THEMEGUARD` across all pages); completed live vector lowering and atomic helpers (`attach_data_bar_ops`, `attach_icon_set_ops`, `attach_text_callout_ops`, `attach_color_by_value_ops`, `clear_data_graphic_ops`) in `officina-diagram/src/containers.rs` with all coordinates finite and bounded within `MAX_COORD`; added `routing::find_connector_at_shape` and `routing::split_connector_with_shape_ops` (splitting `A -> B` into `A -> Mid -> B` preserving style, arrows, routing mode, layer, and `ToPart = 3` dynamic glue in one atomic undoable transaction); verified with `officina-diagram/tests/wave6_engine_tests.rs` (**77/77** `officina-diagram` tests across `--features png`, default, and `--no-default-features`, plus release `scale_bench` **4/4**).
- **Lossless `.vsdx` theme/field/DataGraphic round-trip, compressed `.drawio` writer, and 84-case interop corpus (`3c6081266`):** Extended `officina-convert/src/vsdx/{read,write}.rs` to round-trip DrawingML `visio/theme/theme1.xml` palettes/fonts, `<fld>` fields & `DIMFORMAT(...)` dimension cells, connection points, hyperlinks, `User.AtriumDataGraphic` rules merged cleanly with `DataGraphic` master IDs, `Color::ThemeSlot` `THEMEVAL`/`TINT`/`SHADE` formulas, and canonical member-side `DEPENDSON(1|4, ...)` / Callout `DEPENDSON(2, ...)` structure relationships with cycle-guarded resolution; added compressed `<diagram>` writer option (`base64(raw_deflate(percent_encode(mxGraphModel)))`) in `officina-convert/src/drawio/write.rs` while keeping `--no-default-features` free of XML/image/zip parsers; expanded `corpus_diagram --adversarial` to **84/84** passing in both debug and release (`officina-convert --lib` **104/104**).
- **Theme picker, connector split-insert, Data Graphics inspector, and 27-check VM gate (`82d87908f`):** Wired `Doc::apply_theme`, 6-preset `THEME` picker in `PAGE PROPERTIES` Inspector, and 6 `Theme: ...` Command Palette entries (`atrium-diagram/src/{doc,inspector,palette,app}.rs`); wired automatic connector split-insert on single-shape drag-drop (`DragMode::Move`, snapshotting 1D connectors in `begin_preview` with O(N) `HashSet` tracking and testing pre-detour connector geometry in `commit_preview_with_split_insert`), `insert_quick_shape`, and 2D stencil `place_master` as a single undoable transaction (`atrium-diagram/src/{doc,canvas,stencil_dock}.rs`); added `DATA GRAPHICS` Inspector controls (`Data Bar`, `Icon Set`, `Callout`, `ColorVal`, `Clear`) with safe bounded property seeding/in-place empty reuse; added 3 headless UI tests (**44/44** `atrium-diagram` tests: 3 lib + 41 `ui_tests` passing in both default and `--features local-decode`, `cargo tree` 0 forbidden parsers, `licence-audit.py` 255/255 clean).
- **Wave 6 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **27/27 ok, 0 failed** — parser-in-core audit clean; **10/10** Capsicum `officina-convert` round-trips + **3/3** adversarial refusals; **8/8** native FreeBSD 16 `arm64` HVF `officina-diagram` suites (**77/77** tests: `unit` `19/19`, `d1` `6/6`, `d2` `9/9`, `layout` `16/16`, `fields_code` `8/8`, `pro_vector` `9/9`, **`wave6` `6/6`** in `0.01 s`, release `scale_bench` `4/4` in `0.61 s`: 1k-shape cold open `113.98 ms` `< 250 ms`, 2k-shape pan/zoom `0.96 ms` median `< 8 ms` / `526.2×` hit-test, 20-connector live reroute `2.58 ms` `< 8 ms`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, `206,243 B`) showing emerald `DataBar` (`82%`) on `Atrium Ingress`, green `Check` `IconSet` on `Laminar Core`, amber `Tier: CAS` `TextCallout` pill above `Tessera Store`, `THEME (AtriumWave4)` 6-preset picker in the right Inspector, live `7.50 in` Dimension Line, `Architecture — Page 1/1` live `<fld>` title block, `QuickStyle Theme`, 20°-rotated translucent PNG, arc line jump, Mini-map, and Page Tabs + Status Bar; clean PSCI `SYSTEM_OFF` poweroff and disposable disk cleanup verified.

### 9.7 Wave 7 as built (2026-12-02)

Three Wave 7 commits (`2cf0cdbb6`, `0d42b1f53`, `3d0009036`) added native diagram review comments, Visio Cross-Functional Swimlane & Org-Chart smart builders, 6 built-in clean-room starter templates, CSV/JSON Shape-Data export & bulk CSV import, lossless `[MS-VSDX]` `visio/comments.xml` round-trip, Template Gallery & Comments Review UI, and the 28-check FreeBSD 16 `arm64` HVF VM gate:

- **Native review comments, Cross-Functional Swimlane & Org-Chart builders, and 6 starter templates (`2cf0cdbb6`):** Added bounded `CommentAuthor`/`CommentEntry` (`MAX_COMMENT_AUTHORS = 256`, `MAX_COMMENTS_PER_PAGE = 1_024`, `MAX_COMMENT_BYTES = 8_192`, finite-coord enforcement) to `officina-diagram/src/model.rs`, optional backwards-compatible `CHUNK_COMMENTS = 8` codec in `native.rs`, invertible undoable `DiagramOp::{AddComment, EditComment, SetCommentResolved, DeleteComment, SetCommentAuthor, RemoveCommentAuthor}` + journal tags `22..=27` in `ops.rs`/`journal.rs`, CRUD helpers in `comments.rs`, and crisp amber/green numbered pin badges in `draw.rs` rendered only when `!opts.for_print` (omitted cleanly on print/PDF/SVG export). Added `officina-diagram/src/swimlanes.rs` (`SwimlaneOrientation::{Horizontal, Vertical}`, `create_cross_functional_flowchart_ops`, `add_swimlane_ops`, `add_org_subordinate_ops`) and 6 clean-room starter templates in `officina-diagram/src/templates.rs` (`blank-architecture`, `microservices`, `cross-functional-bpmn`, `org-chart`, `er-schema`, `office-floor-plan`). Verified with `officina-diagram/tests/wave7_tests.rs` (**85/85** `officina-diagram` tests across `--features png`, default, and `--no-default-features`, plus release `scale_bench` **4/4**, `licence-audit.py` **84/84** clean).
- **CSV/JSON Shape-Data export/import, lossless `.vsdx` `visio/comments.xml` round-trip, and 91-case adversarial corpus (`0d42b1f53`):** Added zero-parser (`--no-default-features` safe) CSV/JSON Shape-Data export (with spreadsheet formula-injection neutralization) and bulk CSV Shape-Data import in `officina-convert/src/shape_data.rs`; wired lossless `[MS-VSDX]` `visio/comments.xml` read/write (authors, positions, timestamps, shape links, hostile bounds) in `officina-convert/src/vsdx/{read,write}.rs`; expanded `corpus_diagram --adversarial` to **91/91** passing in both debug and release (`officina-convert --lib` **109/109**, `--no-default-features --lib` clean, `licence-audit.py` **185/185** clean).
- **Template Gallery, Comments Review Panel, Smart Builders UX, CSV/JSON export, and 28-check VM gate (`3d0009036`):** Wired `atrium-diagram` (`doc`, `app`, `inspector`, `palette`, `files`, `bin/atrium_diagram.rs`) with New-from-Template Gallery (`Tmpl` toolbar & Command Palette, draining `take_replaced_doc()` so `run.target` clears and a fresh autosave dir binds), Comments Review Panel & inline Inspector comment add/resolve/delete (`Cmt`), 1-click Cross-Functional Swimlane / Add Swimlane / Add Org Subordinate (`SMART BUILDERS` Inspector & Command Palette), and CSV/JSON Shape-Data Scrinium Save As export (`Format::{Csv, Json}`). Verified: `atrium-diagram` **47/47** (3 lib + 44 `ui_tests`, `cargo tree --offline -e normal` 0 XML/SVG/image parsers, `licence-audit.py` **255/255** clean).
- **Wave 7 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **28/28 ok, 0 failed** — parser-in-core audit clean; **10/10** Capsicum `officina-convert` round-trips (including live `visio/comments.xml` `"Verify failover path"` attached to `ShapeID="2"` `Atrium Ingress` in `.vsdx`) + **3/3** adversarial refusals; **9/9** native FreeBSD 16 `arm64` HVF `officina-diagram` suites (**85/85** tests, including `guest_officina_diagram_wave7` **8/8 reconciled** in `0.05 s`, release `scale_bench` **4/4** in `0.64 s`: 1k-shape cold open `120.02 ms` `< 250 ms`, 2k-shape pan/zoom `1.00 ms` median `< 8 ms`, 20-connector live reroute `2.38 ms` `< 8 ms`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, `218,715 B`) confirming amber review comment pin badge `1` on `Atrium Ingress`, `Tmpl`/`Cmt` toolbar buttons, and `SMART BUILDERS` in the Inspector; clean PSCI `SYSTEM_OFF` poweroff and disposable disk cleanup verified.

### 9.8 Wave 8 as built (2026-12-03)

Three Wave 8 commits (`3b7d2193a`, `9526db227`, `e8b774387`) added the Visio Diagram Validation Engine with atomic off-page auto-fix, safe Hyperlink resolution & click-to-jump navigation, bidirectional PlantUML (`.puml`/`.plantuml`) import & export, interactive multi-page PDF 1.7 bookmarks/hyperlinks/notes, bulk CSV Shape-Data UI import, and the 30-check FreeBSD 16 `arm64` HVF VM gate:

- **Validation Engine, safe hyperlink resolver, PlantUML export, and interactive PDF 1.7 (`9526db227`):** Added `officina-diagram/src/validate.rs` (`Severity`, `RuleSet::{All, Flowchart, Integrity, ReviewReadiness}`, `MAX_VALIDATION_ISSUES = 1_024`, `validate_diagram`/`validate_page` covering `FLOW_UNCONNECTED_CONNECTOR`, `FLOW_ORPHAN_SHAPE`, `FLOW_DECISION_OUTDEGREE`, `FLOW_SELF_LOOP`, `SHAPE_EMPTY_LABEL`, `SHAPE_OUT_OF_PAGE_BOUNDS`, bounded `SHAPE_OVERLAP`, `COMMENT_UNRESOLVED`, `SHAPESHEET_FORMULA_ERROR`, plus atomic undoable `fix_out_of_bounds_ops`), `officina-diagram/src/hyperlinks.rs` (`HyperlinkTarget::{InternalPage, ExternalUrl}` enforcing strict `https://`/`http://`/`mailto:` scheme allowlist and atomic undoable `set_shape_hyperlink_ops`/`clear_shape_hyperlink_ops`), and `code_export::export_plantuml` (`@startuml`/`@enduml` with neutralized `/'` comments and `"API Gateway"` classification). Added PDF 1.7 `/Outlines` page bookmarks, `/Annot /Subtype /Link` (`/GoTo` `/Dest` + strictly escaped `/URI` allowlist, duplicate `page_indices` guarded via `claimed_page_refs`), and optional `/Annot /Subtype /Text` review comment notes (`DiagramPdfOptions::with_comments(bool)`, default `false`) in `officina-pdf/src/diagram.rs`. Verified: `officina-diagram` **92/92** (`--features png`, `--no-default-features`, release `scale_bench` **4/4** in `0.21 s`), `officina-pdf` **39/39** (27 lib + 12 print, `--no-default-features --lib` clean), `licence-audit.py --offline` **0 failing** (158 crate versions).
- **`text/x-plantuml` MIME registration, jailed Capsicum PlantUML importer, and 97-case corpus (`3b7d2193a`):** Registered `text/x-plantuml` (`.puml`/`.plantuml`) in `atrium-types/src/lib.rs` (**11/11** passed); added `#[cfg(feature = "read")]`-gated pure-Rust PlantUML parser in `officina-convert/src/plantuml/{mod,read}.rs` (`MAX_PUML_BYTES = 4 MiB`, `MAX_PUML_LINES = 50_000`, `MAX_PUML_NODES = 2_000`, `MAX_PUML_EDGES = 8_000`, `MAX_PACKAGE_DEPTH = 16`, UTF-8 boundary-safe helpers, neutralizing `!include*`/`!define`/`!definelong`/`!function`/`!procedure`/`!$var` with path-free `Kind::Inert` notes, `{ ... }` Visio containers, `object` blocks, Sugiyama TB/LR layout) wired to `officina-convert puml|plantuml`; expanded `corpus_diagram --adversarial` to **97/97** passing in debug & release (`officina-convert --lib` **115/115**, `--no-default-features --lib` excluding `plantuml::read` clean, `licence-audit.py` **185/185** clean).
- **Validation Panel, interactive Hyperlinks, PlantUML export, CSV Shape-Data import, and 30-check VM gate (`e8b774387`):** Wired `atrium-diagram` (`app.rs`, `inspector.rs`, `canvas.rs`, `doc.rs`, `palette.rs`, `files.rs`, `bin/atrium_diagram.rs`, `print.rs`, `atrium.toml` `text/x-plantuml` `mode = "view"`) with the Check Diagram Validation Panel (`Chk`, click-to-jump across pages/comments, undoable `Auto-Fix Off-Page`), Inspector `HYPERLINK` CRUD & Ctrl/Cmd+Click internal-page / Monstrator external-URL jump, `Format::PlantUml` export & CSV Shape-Data bulk import (`Doc::import_shape_data_csv`), and fitted 29-button `1280×720` toolbar layout (`Chk` + `Cmd+K` unobstructed). Verified: `atrium-diagram` **50/50** (3 lib + 47 `ui_tests`), `cargo tree --offline -e normal` clean (`0` XML/SVG/image/PlantUML parsers), `portcullis-toml --test app_manifests` **5/5**, `licence-audit.py` **255/255** clean.
- **Wave 8 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **30/30 ok, 0 failed** — host parser-in-core audit clean; **11/11** Capsicum `officina-convert` round-trips (incl. `guest_convert_puml` neutralizing `!include</etc/passwd>` with `note\tinert` and zero `/etc/passwd` leak in stdout/stderr) + **3/3** adversarial refusals; **10/10** native FreeBSD 16 `arm64` HVF `officina-diagram` suites (**92/92** tests: `unit` `21/21`, `d1` `6/6`, `d2` `9/9`, `layout` `16/16`, `fields_code` `8/8`, `pro_vector` `9/9`, `wave6` `6/6`, `wave7` `8/8`, **`wave8` `5/5 reconciled`** in `0.16 s`, release `scale_bench` `4/4` in `0.61 s`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, `220,004 B`) with all 29 toolbar buttons (`Chk` through `Cmd+K`), smooth 2× HiDPI rotated badge, amber pin `1`, and `SMART BUILDERS` cleanly rendered; clean PSCI `SYSTEM_OFF` poweroff and disposable disk cleanup verified.

### 9.9 Wave 9 as built (2026-12-03)

Three Wave 9 commits (`ec5bdbb43`, `7938c62db`, `12be402b1`) added persistent Page Guides & dynamic Smart Alignment/Equal-Spacing Guides, Custom Master authoring & `My Masters` Stencil Dock with cross-page style propagation and Document Stencil export, full-window Presentation Mode (`F5`), bidirectional D2 (`.d2`) import & export, lossless `[MS-VSDX]` `<Shape Type="Guide">` round-trip, and the 32-check FreeBSD 16 `arm64` HVF VM gate:

- **Persistent Page Guides, Smart Guides, Custom Masters/Stencils, and D2 export (`ec5bdbb43`):** Added `GuideAxis::{Horizontal, Vertical}`, `Guide { id, axis, pos_in }`, `MAX_GUIDES_PER_PAGE = 256`, and `Page::guides` to `officina-diagram/src/model.rs`; optional backwards-compatible `CHUNK_GUIDES = 9` in `native.rs` (omitted when empty, bounded `r.count`, rejects NaN/Inf, overflow, duplicate chunk & `page_id`, eager + `LazyDiagram`); invertible `DiagramOp::{SetGuide, RemoveGuide, SetMaster}` (journal tags `28..=30`, preserving tags `18..=19` `AddMaster`/`RemoveMaster`) in `ops.rs`/`journal.rs`; `guides.rs` (`add_guide_ops`/`move_guide_ops`/`remove_guide_ops`/`clear_guides_ops`, `GuideLine::{Align, EqualSpacing}`, `SmartSnapResult`, `compute_smart_guides` capped at `MAX_GUIDE_CANDIDATES = 256`, plus cyan dashed `#0EA5E9` `0.6 pt` `[4, 3]` hairlines in `draw.rs` omitted when `opts.for_print`); `masters.rs` (`create_master_from_selection_ops`, `update_master_style_ops` propagating non-overridden styles across pages while preserving overrides, `extract_document_stencil` + `diagram_to_stencil`); and `code_export::export_d2` (`direction: right|down`, nested containers with dot-qualified edge paths, typed `shape:` kinds, hostile escaping, bounded `MAX_CODE_EXPORT_BYTES` with brace closure). Verified: `officina-diagram` **100/100** (`--features png` & `--no-default-features`, incl. `wave9_tests` **8/8**; release `scale_bench` **4/4** in `0.20 s`), `licence-audit.py` **84/84** clean.
- **`text/x-d2` MIME, jailed Capsicum D2 importer, lossless `.vsdx` `<Shape Type="Guide">` round-trip, and 104-case corpus (`7938c62db`):** Registered `text/x-d2` (`.d2`) in `atrium-types/src/lib.rs` (**11/11** passed); added `#[cfg(feature = "read")]`-gated pure-Rust D2 parser in `officina-convert/src/d2/{mod,read}.rs` (`MAX_D2_BYTES = 4 MiB`, `MAX_D2_LINES = 50_000`, `MAX_LINE_BYTES = 8_192`, `MAX_D2_NODES = 2_000`, `MAX_D2_EDGES = 8_000`, `MAX_D2_DEPTH = 16`, neutralizing `...@...`, `@...`, `vars`/`scenarios`/`layers`/`steps`, `${...}`, and external `icon`/`link` with fixed path-free `Kind::Inert` notes; 19 `shape:` kinds, nested containers, chained arrows, Sugiyama layout) wired to `officina-convert d2`; wired lossless `.vsdx` `<Shape Type="Guide">` read/write (`--no-default-features` safe) in `officina-convert/src/vsdx/{read,write}.rs`; expanded `corpus_diagram --adversarial` to **104/104** passing in debug & release (`officina-convert --lib` **121/121**, `--no-default-features --lib` clean, `licence-audit.py` **185/185** clean).
- **Smart/Page Guides UI, `My Masters` Dock, Presentation Mode (`F5`), D2 format, and 32-check VM gate (`12be402b1`):** Wired `compute_smart_guides` magnetic snap & magenta alignment/equal-spacing overlays during drag (`canvas.rs`, `render.rs`), undoable Page Guides in Inspector & Palette, `Save Selection as Master` / live `My Masters (N)` Stencil Dock / cross-page `Sync Master` style propagation / Document Stencil `.ostencil` & `.vssx` export (`doc.rs`, `stencil_dock.rs`, `inspector.rs`, `files.rs`, `palette.rs`, `app.rs`, `bin/atrium_diagram.rs`), full-window `F5` Presentation Mode with minimal floating HUD (`Prev`/`Page N / M`/`Next`/`Exit`, `Left`/`Right`/`Space`/`Esc`, single-click hyperlink jump) and 30-button `1280×720` toolbar (`1,269 px <= 1,272 px`, `Play` + `Cmd+K` visible), and `Format::D2` + `text/x-d2` (`mode = "view"`) in `atrium-diagram/atrium.toml`. Verified: `atrium-diagram` **54/54** (3 lib + 51 `ui_tests`), `cargo tree --offline -e normal` clean (`0` XML/SVG/image/PlantUML/D2 parsers), `portcullis-toml --test app_manifests` **5/5**, `licence-audit.py` **255/255** clean.
- **Wave 9 FreeBSD 16 `arm64` HVF Vaahana VM gate (`sh scripts/diagram-vm-check.sh`):** **32/32 ok, 0 failed** (full cross-build, no `--skip-build`) — host parser-in-core audit clean; **12/12** Capsicum `officina-convert` round-trips (incl. `guest_convert_d2` neutralizing `...@/etc/passwd` with `note\tinert` and zero `/etc/passwd` leak) + **3/3** adversarial refusals; **11/11** native FreeBSD 16 `arm64` HVF `officina-diagram` suites (**100/100** tests, incl. `guest_officina_diagram_wave9` **8/8 reconciled** and release `scale_bench` **4/4** in `0.64 s`); visually verified `1280×720` live headless `frescod` + `atrium-diagram` screenshot (`scratch/diagram-vm-gate/atrium-diagram-vm.png`, `235,448 B`) confirming crisp cyan dashed horizontal & vertical Page Guides on canvas, `PAGE GUIDES (2)` in Inspector, `My Masters (0)` + `+ Master` / `Export Stcl` footer in Stencil Dock, all 30 toolbar buttons (`Open`..`Play`, `Cmd+K`) unclipped, `Shapes: 11`, amber pin `1`, and minimap; clean PSCI `SYSTEM_OFF` poweroff and zero leftover disposable `.raw` disks verified.

---

## 10. Decisions, with recommendations

1. **Naming: `atrium-diagram` ("Diagram"), `officina-diagram`, `.odiagram` / `.ostencil`.**
   *Recommend yes.* Matches `docs/NAMING.md` (plain English `atrium-*` app name, `officina-*` engine crate), avoids colliding with the existing `officina-draw` chart crate, and signals structured Visio-class diagramming rather than freehand illustration. *Alternative:* `atrium-draw` / `.odraw` (shorter, closer to LibreOffice Draw, but ambiguous with paint/illustration and `officina-draw`).
2. **Native chunked `.odiagram` format + jailed `.vsdx`/`.vssx`/`.vstx`/`.odg` interchange (matching Write/Sheets/Slides D2).**
   *Recommend yes.* Gives instant lazy page/media loading, append-only crash-recovery journaling, and bounded in-process parsing without linking an XML parser into the editor jail. *Alternative:* make `.vsdx` the native on-disk format (simpler user story, but forces XML/ZIP parsing in-process or slow full re-conversion on every open/save).
3. **No Fresco scenegraph or protocol extensions in v1.**
   *Recommend yes.* Fresco's existing `ATRIUM_CORE_FILL`, `ATRIUM_CORE_FILL_TRANSFORM`, `ATRIUM_CORE_GROUP` (`ISOLATE`, `ALPHA_MASK`), `ATRIUM_TEXT_GLYPH_TURN`, and `ATRIUM_CORE_TEXTURE` cover 100% of v1 vector requirements with zero compositor/GPU shader churn. Defer `ATRIUM_CORE_TEXTURE_XF` (and optional blur) to a shared Fresco v2 improvement across Slides, Diagram, and Navigator.
4. **ShapeSheet strategy: render from cached `V` on read (plus mandatory `F` parsing for `NURBSTo`/`PolylineTo`); evaluate core reactive formulas on edit; preserve untouched `F`/`U` verbatim.**
   *Recommend yes.* Guarantees immediate high-fidelity viewing of complex real-world `.vsdx` files on day one while delivering live Visio-class parametric shapes, glue, and containers on edit without blocking v1 on all 200+ obscure Visio functions.
5. **Format scope: `.vsdx`/`.vssx`/`.vstx`/`.vsdm` + `.odg` + `.svg` + PDF/PNG in v1; defer `.vdx` and legacy binary `.vsd` to post-v1.**
   *Recommend yes.* `.vsdx` has been Visio's default format for over a decade and is cleanly documented under `[MS-VSDX]` + OSP. `.vdx` (XML) and `.vsd` (undocumented OLE2 binary via existing `cfb.rs`) can be added later inside the same jailed converter without touching `officina-diagram`.
6. **Macros & external data links: never execute; keep inert byte-for-byte on `.vsdm`/`.vsdx` round-trip (matching Officina D7).**
   *Recommend yes.* Prevents damaging enterprise `.vsdm` files while preserving Atrium's zero-macro-execution security guarantee.
7. **Ship 7 clean-room built-in stencil packs (Basic, Flowchart, UML, Network/Cloud, Org Chart, ER/Database, BPMN/Swimlanes) plus `.vssx` import.**
   *Recommend yes.* Makes `atrium-diagram` immediately productive out of the box without relying on proprietary Visio stencils or non-permissive icon packs.
8. **Use `atrium-sheets`'s modern Scrinium Save As flow (`Filter::save` + `ToParent::Published`) from day one.**
   *Recommend yes.* Avoids repeating `atrium-slides`'s older interim folder-picker Save As and gives atomic saves, ownership preservation, Tessera version history, and recent-file bookmarks immediately.
9. **Defer in-process Write/Slides/Sheets embedding to D6; deliver Tabula SVG+PNG copy/paste in D4.**
   *Recommend yes.* Keeps D1–D5 decoupled and fast to ship while still allowing crisp vector diagram pasting into Write and Slides from the first UI milestone.

---

## 11. Not in scope (v1)

- **Executing VBA macros or COM/Visio add-ins** (D7; kept inert only).
- **Live external database / ODBC / SharePoint / Excel data-source refresh** (cached Shape Data only in v1; Nuntius/Arca courier integration could follow later per [officina.md](officina.md) §11.2).
- **CAD / DWG / DXF engineering drafting** (AutoCAD-class 3D/BIM/parametric constraints).
- **Artistic raster painting or photo manipulation** (pixel brushes, color grading, RAW editing).
- **3D modeling or isometric 3D scene rendering** (2D vector projection only).
- **Real-time multi-user collaboration** (model ops are structured cleanly for future Concursus sync, matching Officina D6).
- **Legacy binary `.vsd` and Visio 2003 `.vdx` import** (deferred post-v1; clean fit for `officina-convert` later).
