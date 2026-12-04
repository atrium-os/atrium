# Officina Visual Design System & UI Chrome (`officina-ui`)

**Status:** proposed 2026-12-04 (supersedes the toolbar-only interpretation of `docs/spec/officina.md` §17 D13 while preserving its canvas-first, keyboard-driven, command-palette principles).

**Scope:** Shared UI architecture for all four Officina desktop apps — `atrium-write`, `atrium-sheets`, `atrium-slides`, and `atrium-diagram` — plus the generic toolkit extensions in `pergola/src/widgets/` and the new shared `officina-chrome` crate.

**Related specs:** [officina.md](officina.md) (§10, §17 D13), [officina-diagram.md](officina-diagram.md) (§5, §6.4), [atrium-visual-language.md](../design/atrium-visual-language.md) (Rev. 2), [pergola.md](pergola.md), [resolution-independence.md](resolution-independence.md).

---

## 1. Problem Statement & Motivation

An audit of all four Officina apps at `1280 × 720` exposed four systemic chrome failures:

1. **Zero adoption of Pergola's rich widgets or Phosphor icons.** Across all four apps there are `0` uses of `pergola::widgets::phosphor`, `0` uses of `Toolbar` (priority overflow), `0` uses of `Slider`, and `0` uses of `Tabs`/`PanelButton`. Every top toolbar is a flat row of hardcoded-width text `Button`/`MenuButton` widgets.
2. **Menu-stuffing and stacked sub-bars.** `atrium-sheets` buries 215 commands in a single scrolling `Data ▾` menu and 51 in `Format ▾` (with zero direct B/I/U, number format, border, or align buttons) and hijacks the `28 px` bottom sheet-tab strip for 14 modal bars. `atrium-write` packs 55 items into `Insert ▾`, overflows its `1266 px` toolbar (`0 px` left for document title), and stacks `96–144 px` transient sub-bars (`MARGIN_H`, `STYLE_H`) that consume more vertical height than a compact ribbon.
3. **Button-stuffing and text-button walls.** `atrium-diagram` packs 30 cryptic abbreviated text buttons (`Tmpl`, `Conn`, `Dim`, `Vert`, `FitPg`, `Cmt`, `Chk`) into `44 px` with hard-clip overflow (`1272 px`), renders plain-text shape rows in its unscrollable `220 px` dock (clipping after 5 shapes), fills its unscrollable `272 px` Inspector with 23 identical text buttons (including `"Wht"`/`"Blu"`/`"Grn"` text strings instead of color swatches and numeric `0..45` arrow cyclers), and shrinks the `1280 × 720` canvas to **`52.8%`** of screen area.
4. **Inconsistent chrome & accent overload.** `atrium-diagram` renders up to 8 simultaneous solid `accent_fill` (`Button::primary`) controls across toolbar, dock, tabs, and status bar — violating Atrium's calm visual language. File/Undo/Redo, Zoom, Find, Comments, and Command Palette are duplicated inconsistently across the four apps (`atrium-slides` lacks formatting UI and Zoom entirely).

---

## 2. Design Principles & Atrium Visual Language Compliance

Officina inherits **`docs/design/atrium-visual-language.md` (Rev. 2)** and **`pergola/src/theme/tokens.rs`** verbatim:

1. **Cool slate neutrals + Atrium deep-teal brand mark + restrained Romanesque amber-bronze accent.**
   - All surfaces use semantic tokens only (`bg_canvas`, `bg_surface`, `bg_elevated`, `border_default`, `border_strong`, `border_control`, `brand_bg`, `brand_fg`, `brand_border`, `text_primary/secondary/tertiary/disabled`, `state_hover/pressed`, `selection_bg/idle`, `bg_inverse/text_inverse`).
   - `brand_bg`, `brand_fg`, and `brand_border` (`pergola/src/theme/tokens.rs`) derive from Atrium's signature `deep_teal` (`#0A808C`) with `>= 5:1` WCAG contrast in both Light (`#076570` on `#E4F2F4`, border `#B6DCE0`) and Dark (`#62CDD9` on `#133036`, border `#1F4E56`) modes.
   - **Zero hardcoded hex colors** in chrome widgets (exception: document-content swatch palettes inside `ColorSwatchGrid` / `ThemePaletteCard`, which represent user document ink/fills). Light and Dark themes flip in a single frame when `frescod` changes `Semantic::mode`.
2. **Strict accent restraint (fixing accent overload).**
   - Solid **`accent_fill`** (`#9E6628`, `text_on_accent`) is reserved for **at most one primary CTA per window** (e.g., `Present` in Slides, or the primary confirm button of an open dialog).
   - **Active Ribbon mode pill** sits inside the centered **Architectural Stone Capsule** (`bg_elevated` fill, `1 px border_control` edge, `accent_fg` Medium label, centered `14×2 px` `accent_mark` bottom micro-bar); **Inspector tabs** use a `2 px` `accent_mark` bottom underline + `text_primary` label (`visual-language.md §14.2 Tabs`), never a solid filled block.
   - **Toggled states** (active drawing tool, `B`/`I`/`U`, `Wrap`, `Format Painter`, `Grid`, `Snap`, `Minimap`) use soft **`accent_bg()` (`accent_100` light / `accent_700` dark) + `accent_fg()` glyph/text** — never solid `accent_fill`.
3. **Icon-first clarity with instant visual affordances.**
   - Every common action is a crisp `16 px` Phosphor glyph (`font::ICONS`, `1.5 px` stroke) with a `500 ms` `bg_inverse` tooltip naming the action and shortcut (`"Bold  Ctrl+B"`).
   - Visual properties are chosen **visually**: color wells + swatch popovers instead of `"Blu"` text; vector line-weight/dash/arrowhead previews instead of numeric IDs; `R×C` hover grid instead of typed row/col boxes; mini vector `PShape` thumbnails for stencils, layouts, charts, and themes.
4. **8 px grid & zero drop shadows.**
   - Between-element spacing strictly obeys `space::{XXS=4, XS=8, SM=12, MD=16}`.
   - Radii strictly obey `radius::{XS=4, SM=6, MD=8, LG=12}`.
   - Elevation is communicated by `bg_elevated` over `bg_surface` over `bg_canvas` with `1 px border_default` hairlines (no drop shadows until Fresco ships a native blur op, `visual-language.md §5`).
5. **Reconciling `officina.md` §17 D13 (Canvas-First Compact 2-Tier Ribbon).**
   - D13 rejected a bloated **120–145 px 3-row classic Ribbon**. Officina adopts the best of **Microsoft Fluent Single-Line Ribbon** (task tabs, Quick Access, split buttons, visual galleries, contextual tabs), **Apple iWork / OmniGraffle** (10–14 icon-first controls + contextual tabbed right Inspector), and **Figma / Linear** (thin vertical dividers, quiet monochrome chrome, bottom-right Zoom slider) inside a **`72 px` Compact 2-Tier Ribbon** (`32 px + 40 px`, foldable to `32 px` via `Ctrl+F1` or double-clicking the active tab).

---

## 3. Unified Chrome Architecture & `1280 × 720` Viewport Budget

### 3.1 Four-Region Window Skeleton

```
┌────────────────────────────────────────────────────────────────────────────┐
│ [❖] Title │ [File▾][Save][↶][↷]   ╭[Format] Insert Page Cite Review View╮   [Search…][◧][⌃] │ 32 px Tier 1 (bg_surface)
├────────────────────────────────────────────────────────────────────────────┤
│ [Font ▾][11−+] │ [B|I|U|S] [A▾][🖍▾] │ [≡≡≡≡] [•▾][1▾] │ [Normal][H1][H2▾] │ 40 px Tier 2 (bg_elevated)
├────────────┬──────────────────────────────────────────────┬────────────────┤
│ (Optional  │                                              │ (Collapsible   │
│  Left Rail │              Document Canvas                 │  Right         │
│  164 px    │              (>= 75% default area)           │  Inspector     │
│  in Slides │                                              │  248 px)       │
│  & Diagram)│                                              │ [Style|Arr|…]  │
├────────────┴──────────────────────────────────────────────┴────────────────┤
│ Page / Doc info (or Diagram Page Tabs)    [Grid][Snap][Map] − [===o===] + 100%▾ [⊡] │ 28 px ZoomStatusBar
└────────────────────────────────────────────────────────────────────────────┘
```

- **Tier 1 — Identity, Quick Access & Centered Stone Capsule Mode Switcher (`32 px`, `bg_surface`, `1 px border_default` bottom hairline):**
  - Far-left **Identity & Quick Access**: `22×22` architectural **`AppMark`** emblem (`radius = 5.0`, `brand_bg` fill, `1 px brand_border` edge, `2 px` left vertical bar + centered `14 pt` Phosphor app icon in `brand_fg`, tooltip `"Officina <App>"`), immediately followed by the truncated document title (`13 pt` `SM` Medium `text_primary`, gracefully shrunk or omitted when narrow so the centered capsule keeps breathing room), a `1 px × 16 px` `Divider::vertical`, and compact `24×24` ghost Quick Access icon buttons (`File ▾`, `Open`, `Save` with `accent_mark` dirty dot, `Save As`, `Undo`, `Redo`).
  - Center **Architectural Stone Capsule Mode Switcher**: horizontally centered `24 px`-tall stone capsule track (`bg_surface`, `1 px border_default`, `radius = 6.0`, `2 px` inner padding) containing 5–6 Atrium-native mode pills (`type_size::SM = 13 pt`) plus **at most 1 Contextual Tab** (`accent_bg` pill + `accent_fg` label when inactive; `accent_bg` + `1 px accent_mark` border when active). Active pill renders elevated `bg_elevated` (`radius = 4.5`) with subtle `1 px border_control` edge, `accent_fg` Medium label, and a centered `14×2 px` `accent_mark` micro-bar tucked along the bottom inner edge. Inactive pills are transparent (`state_hover` on hover) with `text_secondary` text. Centered at `cx = (win_w - capsule_w) * 0.5` and clamped into `[left_end + 8, right_start - 8 - capsule_w]` with zero overlap at `1280 px` and `1024 px`.
  - Far-right **Utility Slot**: compact Command Palette search pill (`MAGNIFYING_GLASS` + `Search…`, tooltip `"Command Palette  Ctrl+Shift+P"`, collapsing to a `24×24` icon on narrow widths), Inspector panel toggle (`SIDEBAR_SIMPLE`), Ribbon collapse toggle (`CARET_UP` / `CARET_DOWN`), and (in Slides only) the `Present` primary `accent_fill` CTA.
- **Tier 2 — Single-Line Action Strip (`40 px`, `bg_elevated`, `1 px border_default` bottom hairline):**
  - Displays **10–14 icon-first controls** (`28 px` height, centered vertically at `y = 6 px`) grouped by `1 px × 20 px` `Divider::vertical` (`8 px` outer padding, `4 px` intra-group gap).
  - Backed by priority-based overflow (`Toolbar::fit` semantics → trailing `DOTS_THREE` overflow popover) so no button ever hard-clips on narrow windows or increased `text_scale()`.
  - Collapses to `0 px` when Ribbon is folded (`Ctrl+F1` or double-clicking the active tab), leaving only the `32 px` Tier 1 strip; clicking a tab while folded opens Tier 2 as a temporary strip until action/dismiss.
- **Contextual Right Inspector (`248 px`, `bg_surface`, `1 px border_default` left hairline):**
  - `32 px` header with compact `Tabs` (`Style | Text | Arrange | Data`, app-scoped) + `×` close glyph.
  - Body wrapped in `pergola::widgets::ScrollView` — **never silently drops sections** at `720 px` height.
  - Sections separated by `12 px` spacing, `11 px` (`type_size::XS`) Semibold uppercase `text_secondary` headers, `24–28 px` compact controls.
- **Unified Bottom `ZoomStatusBar` (`28 px` default; `26 px` compact in Sheets, `bg_surface`, `1 px border_default` top hairline):**
  - Left: App-owned slot (document/page/word stats in Write; selection `Avg/Count/Sum` + calc/macro/import-notes badges in Sheets; slide counter + `Notes` toggle in Slides; compact Page Tabs + `+` + `⋯` page-ops menu in Diagram).
  - Right: Quiet monochrome view toggles (`22×22` ghost `IconButton`s with `accent_bg()` + `accent_fg()` active state) + **Zoom HUD** (`−` `22×22` | `88 px` `Slider` `[0.25..=4.0]` with `100%` detent | `+` `22×22` | clickable `100% ▾` preset menu opening `Side::Above` | `Fit` `22×22` icon button).

### 3.2 `1280 × 720` Pixel & Canvas-Area Budget

Total screen area at `1280 × 720` is **`921,600 px²`**. The **`>= 75.0%` default canvas area floor** requires **`>= 691,200 px²`**.

| App | Top Chrome | Bottom Chrome | Default Side Panels | Default Canvas (`W × H`) | Default Canvas % | Folded Ribbon % | With Inspector Open |
|---|---|---|---|---|---|---|---|
| **`atrium-write`** | `72 px` Ribbon | `28 px` ZoomStatusBar (`100 px` total) | Closed (`0 px`; Inspector `248 px` / Outline `200 px` on demand) | `1280 × 620` (`793,600 px²`) | **86.1%** | 91.7% | `1032 × 620` (69.4%) |
| **`atrium-sheets`** | `72 px` Ribbon + `28 px` Formula Bar | `26 px` Sheet Tabs + `26 px` ZoomStatusBar (`124 px` chrome + `28 px` formula) | Closed (`0 px`; Inspector / Pivot / Filter `248 px` on demand) | `1280 × 568` (`727,040 px²`) | **78.9%** | 84.4% | `1032 × 568` (63.6%) |
| **`atrium-slides`** | `72 px` Ribbon | `28 px` ZoomStatusBar (`100 px` total; Notes `96 px` closed by default) | Left Slide Rail `164 px` (collapsible); Right Inspector `248 px` closed by default | `1116 × 620` (`691,920 px²`) | **75.1%** | 79.9% | `868 × 620` (58.4%; rail hidden: 69.4%) |
| **`atrium-diagram`** | `72 px` Ribbon | `28 px` Unified Page-Tabs + Status + Zoom (`100 px` total, saves `30 px` vs old `30+28`) | Left Visual Stencil Rail `164 px` (3-col `44×44` thumbnails, collapsible); Right Inspector `248 px` closed until selection/toggle; Rulers (`22 px`) **off by default** (toggleable) | `1116 × 620` (`691,920 px²`) | **75.1%** *(was 52.8%!)* | 79.9% | `868 × 620` (58.4%; rail hidden: 69.4%) |

Every app strictly satisfies **`>= 75.0%`** default canvas area at `1280 × 720`, and `<= 100 px` top+bottom chrome (`124 px` chrome + `28 px` formula bar in Sheets). In `atrium-diagram`, moving Page Properties, 6 Theme Swatches, Auto-Layout, and Smart Builders onto the Ribbon frees the unselected Right Inspector and making `RULER_SIZE = 22 px` toggleable (off by default, matching `atrium-write`) increases default canvas area by **+42%** (`486,984 px² → 691,920 px²`; toggling rulers on subtracts `22 px` on top/left to `1094 × 598 = 71.0%`).

---

## 4. `pergola/src/widgets/` Extensions & New Generic Widgets

All extensions below are **strictly backward-compatible** with existing Pergola callers and obey `visual-language.md §14` (keyboard focus rings, `Semantic` Light/Dark tokens, `size::em()` scaling).

### 4.1 Phosphor Icon Expansion & Deterministic `cmap` Verification (`pergola/src/widgets/phosphor.rs`)

- **Current state:** `fonts/phosphor/Phosphor.ttf` (488,636 bytes, MIT, `@phosphor-icons/web 2.1.1`, **Regular weight only**, 1,544 glyphs / 1,513 PUA codepoints `U+E000..=U+EE83`, `post` table v3.0 with no embedded glyph names, no CSS/JSON metadata file in the repo). `pergola/src/widgets/phosphor.rs` currently declares 76 constants.
- **Expansion:** Add ~100–120 verified `@phosphor-icons/web 2.1.1` Regular codepoints covering:
  - *File & History:* `FLOPPY_DISK`, `FILE_PLUS`, `EXPORT`, `PRINTER`, `ARROW_COUNTER_CLOCKWISE` (Undo), `ARROW_CLOCKWISE` (Redo), `SCISSORS`, `COPY`, `CLIPBOARD_TEXT`, `PAINT_ROLLER` (Format Painter), `ERASER` (Clear Formatting).
  - *Text & Paragraph:* `TEXT_B`, `TEXT_ITALIC`, `TEXT_UNDERLINE`, `TEXT_STRIKETHROUGH`, `TEXT_SUBSCRIPT`, `TEXT_SUPERSCRIPT`, `TEXT_AA`, `TEXT_A_UNDERLINE` (Font Color), `HIGHLIGHTER`, `TEXT_ALIGN_LEFT`, `TEXT_ALIGN_CENTER`, `TEXT_ALIGN_RIGHT`, `TEXT_ALIGN_JUSTIFY`, `LIST_BULLETS`, `LIST_NUMBERS`, `TEXT_INDENT`, `TEXT_OUTDENT`, `TEXT_T` (Text Box).
  - *Sheets & Data:* `TABLE`, `CURRENCY_DOLLAR`, `PERCENT`, `HASH`, `FUNCTION` (`fx`), `SIGMA`, `SORT_ASCENDING`, `SORT_DESCENDING`, `FUNNEL` (Filter), `GRID_FOUR` (Borders), `TEXT_COLUMNS`, `ARROWS_MERGE`, `CHART_BAR`, `CHART_LINE`, `CHART_PIE`, `CHECK_SQUARE`, `SNOWFLAKE` / `LOCK_KEY` (Freeze/Protect).
  - *Shapes, Slides & Diagram:* `CURSOR` (Select), `LINE_SEGMENT`, `FLOW_ARROW` / `SHARE_NETWORK` (Connector), `PEN_NIB`, `RULER`, `POLYGON` / `VECTOR_TWO` (Vertex), `RECTANGLE`, `CIRCLE`, `DIAMOND`, `SHAPES`, `SLIDESHOW` / `PRESENTATION_CHART`, `SWATCHES` / `PALETTE`, `MAGIC_WAND` / `SPARKLE`, `ALIGN_LEFT`, `ALIGN_CENTER_HORIZONTAL`, `ALIGN_RIGHT`, `ALIGN_TOP`, `ALIGN_CENTER_VERTICAL`, `ALIGN_BOTTOM`, `DISTRIBUTE_HORIZONTAL`, `DISTRIBUTE_VERTICAL`, `UNITE`, `SUBTRACT`, `INTERSECT`, `EXCLUDE`, `STACK` / `LAYERS`, `EYE`, `EYE_SLASH`, `MAGNET` (Snap), `MAP_TRIFOLD` (Minimap), `GRID_NINE`, `CHAT_TEXT` (Comment), `LINK`, `BOOKMARK_SIMPLE`, `NOTE_PENCIL`, `CARET_UP`, `CARET_LEFT`, `MINUS`, `CORNERS_OUT` (Fit), `ARROWS_IN_SIMPLE`, `FLIP_HORIZONTAL`, `FLIP_VERTICAL`, `ARROWS_CLOCKWISE` (Rotate), `CLOCK_COUNTER_CLOCKWISE` (History), `QUESTION` (Shortcuts).
- **Mandatory deterministic verification check (zero new deps):**
  - Export `pub const ALL: &[(&str, char)]` in `pergola/src/widgets/phosphor.rs`.
  - Add a `#[test]` in `pergola/src/widgets/phosphor.rs` using `swash::FontRef::from_index(&bytes, 0)` (already in `pergola/Cargo.toml`, zero new crates) reading `../fonts/phosphor/Phosphor.ttf` to assert:
    1. Every `(name, ch)` in `phosphor::ALL` lies in `'\u{E000}'..='\u{F8FF}'`.
    2. `font.charmap().map(ch) != 0` — **every declared icon MUST exist in `Phosphor.ttf`'s `cmap` (zero `.notdef` tofu)**.
    3. Zero unintended duplicate codepoints across `phosphor::ALL`.
  - Because `Phosphor.ttf` has `post` v3.0 (no embedded glyph names), UI Wave 1 MUST also render a headless/VM glyph-sheet PNG displaying every `(name, glyph)` pair in `phosphor::ALL` and visually verify that each glyph matches its constant name.
- **Atlas-page discipline (`MAX_ATLAS_PAGES = 32`):**
  - Standardize chrome Phosphor icon sizes strictly to **`14.0` (compact/status)**, **`16.0` (standard toolbar/inspector)**, and **`20.0` (gallery/header)** — at most **3 icon atlas pages**.
  - Never use `pergola/src/icon.rs` (`draw_icon`, 20–80 ops/icon) for chrome icons; Phosphor `Glyph`/`Node::Text` costs **1 op/icon**.

### 4.2 Backward-Compatible Extensions to Existing Widgets

1. **`Button` (`pergola/src/widgets/button.rs`):**
   - `.active(bool)` — renders toggled-on state with `accent_bg()` fill + `accent_fg()` text/icon (and subtle `1 px accent_mark()` border on secondary variant), replacing misuse of `Button::primary`.
   - `.enabled(bool)` — disables click/hover/press, draws `text_disabled` + `border_default` per `§14.1`.
   - `.height(f32)` and `.compact()` (`size::button_height_compact()`, `24 pt`) — removes direct `rect.size.h` mutation.
   - `.icon_size(f32)` — allows pinning `14.0` / `16.0` / `20.0` instead of hardcoded `type_size::MD` (`15.0`).
2. **`MenuButton` & `PanelButton` (`pergola/src/widgets/popup.rs`):**
   - `.tooltip(impl Into<String>)` — wires `ctx.tooltip(...)`.
   - `.align(popup::Align)` — removes hardcoded `popup::Align::End` for `.icon(...)` triggers (`popup.rs:847, 971`) so left/middle toolbar popovers open aligned to their left edge by default (while preserving `Align::End` for `.attached()` shell bar menus).
   - `.side(popup::Side)` — defaults to `Side::Below`; `Side::Above` opens upward in native `Ctx::popup` **and** places headless overlays at `r.y() - gap - h`, enabling bottom-bar popups (`ZoomStatusBar` `100% ▾`, Diagram `⋯`, Sheets `Avg/Count/Sum`) without dropping to raw `Menu`.
   - `.width(f32)`, `.height(f32)`, `.compact()`, `.lead(char)`, `.active(bool)`, and `.enabled(bool)` on both `MenuButton` and `PanelButton`.
   - Fix natural width calculation for `label + caret` so the chevron never collides with the label's last character (fixing Sheets' `Format ▾` collision).
3. **`Segmented` (`pergola/src/widgets/choice.rs`):**
   - `SegmentItem { label: Option<String>, icon: Option<char>, tooltip: Option<String>, active: bool }` supporting icon-only, label-only, or icon+label segments with per-segment tooltips.
   - `.compact()` / `.height(f32)` (`24–28 px` for Ribbon/Inspector).
   - `Segmented::multi(...)` (independent toggle group, e.g., `B | I | U | S`, active segments tinted with `accent_bg()` + `accent_fg()`) alongside existing radio `Segmented::new(...)`.
4. **`Tabs` (`pergola/src/widgets/choice.rs`) & Core Double-Click Plumbing (`pergola/src/{app,interaction,view}.rs`):**
   - `.compact()` / `.height(f32)` (`32 px` Tier 1 / Inspector tabs, `type_size::SM = 13 px`).
   - Optional contextual accent style (`TabItem::contextual(label)` renders subtle `accent_bg()` pill + `accent_fg()` label + `accent_mark()` underline).
   - Add double-click tracking in Pergola core (`last_click: Option<(WidgetId, Point, u64)>` on `InteractionState`, `<= 350 ms` and `<= 4 px` distance via `App::now_ms`) + `Ctx::on_double_click(id, f)`, wiring `Tabs::on_double_click(Fn(usize))` for Ribbon fold/unfold (alongside `Ctrl+F1` and the Tier-1 collapse chevron).
5. **`Ctx::tooltip` Viewport Clamping (`pergola/src/{app,interaction,view,window}.rs`):**
   - Add `viewport: Option<Size>` on `InteractionState` + `App::set_viewport(Size)` (wired automatically from `Window` create/resize; falls back to root node bounds in headless `App::tick()` tests).
   - Clamp tooltip `Rect` horizontally to `[4.0, win_w - tip_w - 4.0]` and flip above the anchor (`anchor.y() - tip_h - 6.0`) when `anchor.bottom() + 8.0 + tip_h > win_h - 4.0`. Guarantees tooltips on bottom status bars and right-edge icons never clip off screen.

### 4.3 New Generic Widgets in `pergola/src/widgets/`

1. **`SplitButton` (`pergola/src/widgets/split_button.rs`):**
   - Two-zone control (`28 px` default / `24 px` compact, `radius_sm`): left primary target (`icon`, optional live indicator bar or short label → `on_primary`) + `1 px` hover seam + right `16 px` `CARET_DOWN` trigger opening either a `Menu` or `PanelButton` popover (`on_menu` / `panel`).
   - Shared outer hover/focus ring, `.active(bool)` (`accent_bg()` + `accent_fg()`), `.enabled(bool)`, `.tooltip(...)`, `.align(popup::Align)`, `.side(popup::Side)`.
2. **`ColorWell` & `ColorSwatchGrid` (`pergola/src/widgets/color_picker.rs`):**
   - `ColorWell`: either a `22×22` standalone color chip (for Inspector rows, `radius_xs`, `1 px border_control`, diagonal `Semantic::danger_fg()` line when `None` — never raw `palette::*`) or a `SplitButton` with a Phosphor glyph + `3 px` live color underline (for Ribbon Font/Fill/Stroke color).
   - `ColorSwatchGrid`: renders rows of `18×18 px` swatches using **direct `Node::Rect` primitives** (1 op/swatch + 1 `border_strong` hover/selection frame — **never `Button` widgets!**), with keyboard arrow navigation, hover hex preview, optional `None / Automatic` chip, and optional `#RRGGBB` `TextField`. An 8×6 palette costs ~55 ops inside its own popup window (0 ops when closed).
3. **`Stepper` (`pergola/src/widgets/stepper.rs`):**
   - Compact `[ − | 11 pt | + ]` numeric widget (`28 px` default / `24 px` compact, `radius_xs`, `1 px border_strong`, IBM Plex Mono `13 pt` value, optional click-to-edit `TextField`, `min`/`max`/`step` clamping, suffix like `"pt"`, `"%"`, `"°"`, `"in"`, mouse wheel + Up/Down arrow support).
4. **`VisualPickerGrid` / `PickerCard` (`pergola/src/widgets/picker.rs`):**
   - Selectable `cols`-column thumbnail grid (`bg_elevated` cards, `1 px border_default`, `2 px accent_mark` ring on selected, `state_hover` overlay, optional `type_size::XS = 11 pt` caption — never `10 pt` `XXS` — and tooltip).
   - Delegates thumbnail drawing to a lightweight callback `Fn(&mut Ctx, Rect, usize)` so callers render cached `Arc<FillParams>` / `Node::Rect` / `Node::Path` / `Glyph` previews cleanly inside either a popover or a scrollable dock.

---

## 5. Shared `officina-chrome` Crate Specification

**Crate path:** `officina-chrome/` (`Cargo.toml` license `MIT OR Apache-2.0`).

**Hard Dependency Boundary (Security / Parser-in-Core Rule):**
- `officina-chrome` depends **ONLY** on `pergola` and `officina-core` (plus `std`).
- **Forbidden dependencies:** zero XML parsers (`roxmltree`, `quick-xml`), zero ZIP/archive crates, zero image decoders, zero format converters, zero `officina-text`/`officina-grid`/`officina-slides`/`officina-diagram` dependencies. Every app's `cargo tree -e normal` remains parser-free.

### 5.1 Public Modules & API Surface

| Module | Key Types / Builders | Purpose |
|---|---|---|
| `ribbon.rs` | `OfficinaRibbon`, `AppMark`, `RibbonTab`, `RibbonGroup`, `RibbonControl`, `QuickAccessBar`, `RibbonState { active_tab, collapsed, overflow_menu }` | Renders the `72 px` (`32 + 40`, or `32 px` collapsed) unified 2-tier Ribbon with far-left `AppMark` (`brand_bg`/`brand_fg`/`brand_border`), truncated title, Quick Access icons, centered Stone Capsule Mode Switcher (`bg_elevated` active pill + `14×2` `accent_mark` micro-bar + contextual tab pill), `Search…` palette pill, Inspector/collapse toggles, vertical group dividers, and `Toolbar::fit` overflow. |
| `format_clusters.rs` | `FontCluster`, `ParagraphCluster`, `TextFormatState`, `TextFormatAction` | Shared Ribbon/Inspector clusters: Font Family `Dropdown`, Size `Stepper`, `B I U S` multi-`Segmented`, Text/Highlight `ColorWell` `SplitButton`s, Align radio `Segmented`, Bullet/Numbered list `SplitButton`s, Indent/Outdent `IconButton`s. |
| `fill_stroke.rs` | `FillStrokePanel`, `FillKind { None, Solid, Linear, Radial, Hatch }`, `StrokePreviewPicker`, `ArrowheadPicker`, `CachedStrokePreviews` | Shared `Solid \| Linear \| Radial/Hatch \| None` fill tabs + `ColorSwatchGrid` (Theme 6×5 + Standard 1×8 + Recent 1×6 + `#RRGGBB`) + opacity `Slider`. Cached vector line-weight (`0.5..6 pt`), dash-pattern (`Solid/Dash/Dot/DashDot`), and Begin/End arrowhead visual pickers. |
| `pickers.rs` | `GridSizePicker` (`R×C` hover table grid, default `8×6`, live `"R × C Table"` footer), `BorderZonePicker` (interactive 9-zone cell-border diagram), `AlignDistributeGrid` (`2×3` Align + `2` Distribute icon grid), `ThemePaletteCard` (mini 4-swatch + name theme card). | Reusable graphical popovers & Inspector matrices built on `Node::Rect`/`Node::Path` + `VisualPickerGrid` (zero text-button walls). |
| `status_bar.rs` | `ZoomStatusBar`, `ZoomState { zoom: f32, presets: &'static [f32] }`, `StatusToggle` | Unified `28 px` default / `26 px` compact (Sheets) bottom bar: left app-slot (stats or compact page tabs) + right quiet monochrome `StatusToggle`s (`accent_bg()` + `accent_fg()` when on) + interactive Zoom HUD (`−`, `88 px` `Slider` `[0.25..=4.0]`, `+`, `100% ▾` with `Side::Above`, `Fit`). |
| `palette.rs` | `CommandPalette<Cmd>`, `PaletteEntry<Cmd>`, `PaletteState` | Promoted from `atrium-diagram/src/palette.rs`: fuzzy-searchable modal overlay with category chips, shortcut badges, keyboard nav (`Up`/`Down`/`Enter`/`Esc`), bounded display rows. |
| `inspector.rs` | `InspectorShell`, `InspectorTab`, `InspectorSection` | Standardized `248 px` scrollable right-hand Inspector container (`bg_surface`, `32 px` underline tab header, `ScrollView` body, `11 px` uppercase section headers, collapse button). |

### 5.2 Unified Keyboard Shortcuts (Resolving the `Ctrl+K` Conflict)

| Action | Shortcut (All 4 Apps) | Notes |
|---|---|---|
| **Command Palette** | **`Ctrl+Shift+P` / `Cmd+Shift+P`** | Universal across Write, Sheets, Slides, Diagram + Ribbon `Search…` pill. **Dispatch rule:** match `Ctrl+Shift+P` *before* `Ctrl+P` (`Print` must check `!modifiers.shift`, fixing `atrium-diagram/src/app.rs:2998`). |
| **Command Palette (Diagram alias)** | `Ctrl+K` / `Cmd+K` *(Diagram only, outside text edit)* | Preserves existing `atrium-diagram` muscle memory and headless UI tests (`ui_tests.rs`). |
| **Insert Hyperlink** | **`Ctrl+K` / `Cmd+K`** *(Write, Sheets, Slides)* | Standard Office convention; zero conflict with Command Palette. |
| **Fold / Unfold Ribbon** | **`Ctrl+F1`** (or double-click active tab) | Toggles `72 px ↔ 32 px`. |
| **Toggle Inspector** | **`Ctrl+Alt+I`** (or Tier-1 `SIDEBAR_SIMPLE`) | Opens/closes right `248 px` Inspector. |
| **Zoom (App-Native Preserved)** | **Write / Slides:** `Ctrl+=` / `Ctrl+-` / `Ctrl+0` (100%) / `Ctrl+Shift+0` (Fit)<br>**Sheets:** `Ctrl+Alt+=` / `Ctrl+Alt+-` *(preserves Excel `Ctrl+0` Hide Cols, `Ctrl+-` Delete Cells, `Ctrl++` Insert Cells)*<br>**Diagram:** `Ctrl+=` / `Ctrl+-` / `Ctrl+0` (`ZoomFit`) / `Ctrl+1` (`ZoomReset` 100%) | Preserves 100% of existing app bindings & tests while unifying the bottom-right `ZoomStatusBar` HUD. |
| **Standard File/Edit/Format** | `Ctrl+O/S/Shift+S/P(!shift)/Z/Y/F/H/B/I/U` | 100% preserved across all 4 apps. |

---

## 6. Per-App Concrete UI Blueprints

### 6.1 `atrium-diagram` (Vector Diagramming)

*Eliminates:* the 30-abbreviated-text-button `44 px` toolbar, unscrollable text-only stencil list (only 5 visible), unscrollable 23-text-button unselected Inspector, `"Wht"`/`"Blu"`/`"Grn"` swatch text buttons, numeric `BegArrow: 0` cyclers, 6 loose page-tab buttons, and 8 simultaneous solid amber-bronze toggles.

- **AppMark & Ribbon Tabs (`72 px`, `AppMark { FLOW_ARROW, "Officina Diagram" }`):**
  1. **`Draw`**: Tool `Segmented` (`Select`, `Connector ▾` [Ortho/Straight/Curved icons], `Pen`, `Text`, `Dimension`, `Vertex`) `|` Insert `SplitButton`s (`Shape ▾`, `Table` `GridSizePicker`) `|` `Format Painter` `|` Quick Fill & Stroke `ColorWell` `SplitButton`s `|` Quick `B I •` + Size `Stepper` (contextual to text/shape).
  2. **`Insert`**: **Visual Smart-Builder Gallery** (mini vector cards: Swimlane H/V, `+ Lane`, Org Chart, Mind Map, Timeline, Table `R×C`, Legend, BOM) `|` Visual Templates gallery `|` Hyperlink `|` Guides (`+ H`, `+ V`, Clear).
  3. **`Arrange`**: **Visual Auto-Layout Gallery** (6 mini graph glyphs: Top-Down, Left-Right, Bottom-Up, Right-Left, Org Tree, Force Network) `|` `AlignDistributeGrid` (`2×3` + Match W/H) `|` Group/Ungroup `|` Z-Order 4-icon strip (Front/Fwd/Bwd/Back) `|` Boolean Ops popover (Union/Subtract/Intersect/Exclude icons) `|` Fit Page to Content.
  4. **`Canvas`**: **Compact `28 px`-tall horizontal `ThemePaletteCard` chips** (`[●●●● Name]`: 4 inline chips + `▾` full 6-theme gallery popover covering `Atrium Classic`, `Nordic Slate`, `Terracotta`, `Blueprint`, `Forest Edit.`, `High-Contrast` — replacing the 6 plain text buttons!) `|` Line Jumps `Segmented` (`Arc | Gap | None`) `|` Rulers toggle (off by default to preserve `>= 75%` canvas) `|` Page Size / Orientation / Units `|` Background Page picker.
  5. **`Review`**: Find & Replace `|` Comments toggle + Add Comment `|` **Check Diagram** (with live issue-count badge) `|` Diff/Compare `|` Undo History overlay `|` Export (`SVG / PNG / PDF`) `|` Print `|` Present (`PLAY`).
  - *Contextual Tab:* **`[Table]`** (`+ Row`, `+ Col`, Edit Cell, Header Stripe toggle) when `find_table_for_shape` matches; **`[Connector]`** (Ortho/Straight/Curved, Arrowheads, Line Jump, Clear Waypoints) when a 1D connector is selected.
- **Left Dock (`164 px`, collapsible, `ScrollView` / `VirtualList`):**
  - Compact `Segmented` (`Stencils | Layers`) + Search `TextField` + **Pack `Dropdown`** (replaces 9 tall stacked pack buttons that ate 252 px!).
  - **3-Column Vector Thumbnail Grid (`44×44 px` tiles, `6 px` gaps):** renders cached `Arc<FillParams>` mini-vectors of Rectangle, Rounded Rect, Ellipse, Diamond, Cylinder, Cloud, Actor, Swimlane, Mind Map, Timeline, etc. with tooltips — **15–18 shapes visible above the fold** + smooth scroll for the full pack. Compact icon footer (`+ Master`, `Export`, `Load`).
  - **Layers Tab:** scrollable rows with crisp Phosphor icon toggles (`EYE`, `LOCK_SIMPLE`, `PRINTER`, color dot) replacing `V/L/P/A/C` letter buttons.
- **Right Contextual Inspector (`248 px`, `InspectorShell` with `ScrollView`, closed when unselected, auto-opens on selection or toggle):**
  - **`Style` tab:** `FillStrokePanel` (`Solid | Linear | Hatch | None` + `ColorWell` + swatch popover) · Stroke `ColorWell` + `StrokePreviewPicker` (visual weight + dash) + `ArrowheadPicker` (visual Begin/End arrows) · Opacity `Slider` (`0–100%`) · Rich-Text bar (`B I U •` + Size `Stepper`).
  - **`Arrange` tab:** `X / Y / W / H` 2×2 Mono `Stepper`s · `Angle` `Stepper` + `Flip H/V` icons · Connector Routing `Segmented` (`Ortho | Straight | Curved`) + Line Jump + Clear Waypoints (1D only) · `AlignDistributeGrid` (2+ selected).
  - **`Data` tab:** Typed Shape Properties CRUD · Data-Graphic visual chips (Progress Bar / Icon Set / Callout) · collapsible ShapeSheet formula drawer · contextual Table block (`+ Row`, `+ Col`, cell edit).
- **Bottom Unified `ZoomStatusBar` (`28 px`):**
  - Left: Page tabs (`Architecture`, `[BG] TitleBlock`, `+`) + compact `⋯` menu (`Side::Above`: `Rename`, `Duplicate`, `Delete`, `Background`, `Link BG`) — eliminates the separate `30 px` tab bar and 6 loose buttons.
  - Center: Quiet `text_secondary` readout (`11 shapes · Sel: 0 · 0.00, 0.00 in`).
  - Right: Quiet monochrome icon toggles (`Grid`, `Snap`, `Minimap`, `Rulers` — `accent_bg()` + `accent_fg()` when on) + Zoom `Slider` (`− [===o===] +` `67% ▾` `Fit`).

### 6.2 `atrium-slides` (Presentations)

*Eliminates:* flat text `Slide ▾`/`Shape ▾`/`Arrange ▾` menus, total absence of formatting/theme/zoom UI, and cramped toolbar.

- **AppMark & Ribbon Tabs (`72 px`, `AppMark { PRESENTATION_CHART, "Officina Slides" }`) + Persistent Right `Present` Primary `accent_fill` CTA** (`PLAY` + `Present`):
  1. **`Format`**: **New Slide `SplitButton` with Visual Layout Thumbnail Grid** (mini wireframe previews: Title, Title+Content, Two-Column, Section, Image+Caption, Blank) `|` Text Box, **Visual Shape Gallery** popover, Picture, `GridSizePicker` (Table) `|` `FontCluster` compact (`B I U`, Size `Stepper`, Font Color `ColorWell`, Align `Segmented`) `|` Arrange `SplitButton`.
  2. **`Insert`**: Visual Shape Gallery (Basic, Arrows, Callouts, Flowchart) `|` Chart Thumbnail Gallery `|` `GridSizePicker` (Table) `|` Picture `|` Slide Chrome toggles (Slide #, Footer, Date, Apply to All).
  3. **`Theme`**: **Visual `ThemePaletteCard` strip + gallery** (mini slide bg + 4 accent chips + font preview) `|` Slide Size (`16:9 | 4:3` `Segmented`) `|` Background `ColorWell` `|` Master/Layout reset & toggle.
  4. **`Arrange`**: `AlignDistributeGrid` `|` Group/Ungroup `|` Z-Order 4-icon strip `|` Transform & Flip `|` Slide utilities.
  5. **`Deck`**: Present from Start / Current Slide `|` Rehearse & Transitions `|` Export PDF / Print / File utilities.
  - *Contextual Tabs:* **`[Shape]`** / **`[Table]`**.
- **Left Slide Rail (`164 px`, collapsible):** Retains virtualized visual slide thumbnails (`128×72 px` 16:9 cards, `accent_mark` active border, dim hidden mask) + compact `+ New Slide` icon+label footer.
- **Right Contextual Inspector (`248 px`, closed by default, opens on `Format`/toggle):** Tabs **`Slide | Format | Arrange`**:
  - `Slide`: Layout thumbnail switcher, Background fill `ColorWell`, Slide Chrome checkboxes (Number/Footer/Date), Notes quick toggle.
  - `Format`: `FillStrokePanel` (`Solid | Linear | Radial | None`, `ColorWell`, `StrokePreviewPicker`, Opacity `Slider`, Corner Radius `Stepper`) + `FontCluster`/`ParagraphCluster` for text frames.
  - `Arrange`: `X / Y / W / H` `Stepper`s, Rotation `Stepper` + `Flip H/V`, `AlignDistributeGrid`, Z-order 4-icon strip.
- **Bottom `ZoomStatusBar` (`28 px`):** Left: `Slide 3 of 12 · status` + `Notes` toggle icon (opens collapsible `96 px` Speaker Notes drawer). Right: Zoom `Slider` (`− [===o===] +` `100% ▾` `Fit`).

### 6.3 `atrium-write` (Word Processor)

*Eliminates:* `1266 px` overflowing toolbar (`0 px` title), 55-item flat `Insert ▾` mega-menu, 16 stacked `96–144 px` sub-bars (`STYLE_H`, `MARGIN_H`, `Font…`, `Shape`), and text-only color dropdowns.

- **AppMark & Ribbon Tabs (`72 px`, `AppMark { FILE_TEXT, "Officina Write" }`):**
  1. **`Format`**: `FontCluster` (Font Family `Dropdown` `112 px`, Size `Stepper` `68 px`, `B I U S` multi-`Segmented`, `x₂`/`x²`, Font Color & Highlight `ColorWell` `SplitButton`s) `|` `ParagraphCluster` (Align 4-icon `Segmented`, Bullet/Numbered `SplitButton`s, Outdent/Indent) `|` **Inline Style Preview Strip** (3 mini-cards: `Normal`, `Heading 1`, `Heading 2` rendered at preview weight/size + `▾` full Style Gallery) `|` Format Painter & Clear Formatting.
  2. **`Insert`**: **`GridSizePicker` (`8×6` Table hover grid)** `|` Picture `|` Visual Shape & Chart Gallery `|` Hyperlink (`Ctrl+K`) `|` Footnote / Endnote `|` Header / Footer / Page Number `|` Page Break `|` Comment.
  3. **`Page`**: **Visual Margin Preset Popover** (mini page icons: Normal / Narrow / Wide / Custom) `|` **Orientation `Segmented`** (Portrait / Landscape icons) `|` **Columns `Segmented`** (1 / 2 / 3 column mini-page icons + Rule) `|` Spacing & Indent `Stepper`s `|` Line Numbers & Hyphenation toggles.
  4. **`Cite`**: Table of Contents (`Insert / Update`) `|` Captions & Table of Figures `|` Cross-Reference `|` Bookmark `|` Citation / Bibliography.
  5. **`Review`**: Spell Check `|` Track Changes toggle (`accent_bg()` + `accent_fg()`) `|` Prev / Next / Accept / Reject icon cluster `|` Comments `|` Word Count `|` Compare Documents `|` Restrict Editing / Mark as Final / Accessibility.
  6. **`View`**: View Mode `Segmented` (`Page | Continuous | Read`) `|` Ruler toggle `|` Outline Pane toggle `|` Styles/Inspector toggle `|` Find & Replace (`Ctrl+F` compact overlay, never pushes toolbar down by `96 px`).
  - *Contextual Tabs:* **`[Table]`** (Row/Col insert/delete, Merge/Split, Cell Fill `ColorWell`, `BorderZonePicker`, Repeat Header) and **`[Image]`** (**Visual Text-Wrap diagram icons**: Inline / Square / Top-Bottom / Behind / In Front + Align + Alt Text).
- **Right Contextual Inspector (`248 px`, closed by default):** Tabs **`Text | Paragraph | Page`** (plus `Styles` live-preview list from existing `Styles Pane` and `Outline` tree). Retires the `96–144 px` `Font…`/`Para`/`Margin`/`Style`/`Shape` stacked sub-bars.
- **Bottom `ZoomStatusBar` (`28 px`):** Left: `Page 1 of 4 · 1,240 words · Tracking` (clickable word-count/go-to). Right: View Mode mini-icons (`Page/Continuous/Read`) + Zoom `Slider` (`− [===o===] +` `100% ▾` `Fit`). *(Read Mode continues hiding all chrome except page count & `Leave Read Mode`.)*

### 6.4 `atrium-sheets` (Spreadsheet)

*Eliminates:* `215-item` scrolling `Data ▾` menu, `51-item` `Format ▾` menu, `Format ▾` chevron collision, static non-editable Formula Bar with no `fx`, and bottom sheet-tab strip hijacking for 14 modal bars.

- **AppMark & Ribbon Tabs (`72 px`, `AppMark { TABLE, "Officina Sheets" }`):**
  1. **`Format`**: Font & Size `Stepper` `|` `B I U` multi-`Segmented` `|` Fill & Text `ColorWell` `SplitButton`s `|` **`BorderZonePicker` Popover** (interactive 3×3 cell-edge diagram: All / Outer / Inner / Top / Bottom / Double-Bottom / Thick-Box / Diagonal + pen style & color) `|` **Align Dual `Segmented`** (V: Top/Mid/Bottom + H: Left/Center/Right) + `Wrap` & `Merge ▾` icons `|` **Number Format Visual Pills** (`$` `%` `,` `.0→.00` `.00→.0` + Format dropdown) `|` **Conditional Formatting Visual Popover** (mini Color-Scale gradients, Data-Bar previews, 3-Arrow/Traffic-Light icon sets) `|` Format Painter & Clear Formats.
  2. **`Insert`**: **Visual Chart Thumbnail Gallery** (mini vector Column, Bar, Line, Area, Pie, Scatter, Combo cards) `|` PivotTable `|` Format as Table `|` **Sparkline Visual Presets** (Line / Bar / Win-Loss) `|` Picture, Checkbox, Hyperlink (`Ctrl+K`), Comment.
  3. **`Calc`**: AutoSum (`Σ`, `Alt+=`) `|` Function Picker (`fx`) `|` Define Name & Name Manager `|` Trace Precedents / Dependents / Remove Arrows `|` Watch Window `|` Recalculate.
  4. **`Data`**: Sort `A→Z` / `Z→A` + Custom Sort `|` Filter funnel toggle + Reapply + Clear `|` Data Validation `|` Remove Duplicates `|` Text to Columns `|` What-If (Goal Seek / Scenarios / Data Table) `|` Outline Group / Ungroup `|` Browse Versions.
  5. **`Review`**: Spell Check `|` Comments / Thread panel `|` Protect Sheet `|` Compare & Merge Workbooks `|` Document Inspector / Accessibility `|` Import Notes (with badge count).
  6. **`View`**: **Freeze Panes Visual Popover** (Current Cell / Top Row / First Column / Unfreeze) `|` Split View `|` Gridlines / Headings / Formula Bar toggles `|` Custom Views.
  - *Contextual Tabs:* **`[Chart]`** (Type gallery, Series/Axes, Legend, Style) · **`[Table]`** (Total Row, Banded Rows, Filter) · **`[Pivot]`** (Refresh, Field List, Subtotals/Layout).
- **Clean Formula Bar (`28 px`, directly under Ribbon, `bg_elevated`, `1 px border_default` bottom seam):**
  - Name Box (`88 px`, clickable `A1 ▾` Defined Names dropdown & Go To) `|` **`fx` `IconButton`** (opens searchable function picker & argument hints) `|` `✕` / `✓` ghost icons (visible while editing) `|` editable IBM Plex Mono `TextField` synced with `GridView`'s active cell editor.
- **No Bottom-Bar Hijacking:** The 14 transient modal bars that previously overwrote the `26 px` Sheet Tab Strip (`Rename`, `Comment`, `Goal Seek`, `Paste Special`, `Row/Col Size`, `Color`, `Custom Sort`, `Angle`, etc.) move cleanly into **contextual Popovers** (e.g., `ColorSwatchGrid`, `Paste Special` popover) or the **collapsible Right Inspector (`248 px`)** so sheet tabs remain continuously visible and clickable.
- **Bottom Chrome (`26 px` Sheet Tabs + `26 px` `ZoomStatusBar` = `52 px`):**
  - Sheet Tab Strip: `+`, `‹`, `›`, scrollable tabs with color underline + context menu (Rename/Duplicate/Color/Hide/Delete).
  - `ZoomStatusBar`: Left status/mode (`Ready` / `Edit` / `Calculating…` / `Macros inactive` chip / `Import Notes` chip); right clickable `Avg · Count · Sum` summary + Zoom `Slider` (`− [===o===] +` `100% ▾`).

---

## 7. Fresco Op-Budget, Atlas-Page & Performance Contract

Every implementation wave MUST satisfy these hard budgets (measured via `pergola::inspect` / headless scene counts):

| Metric | Hard Ceiling | Target / Mechanism |
|---|---|---|
| **Persistent Chrome Scene Ops** | `< 8,000` (Fresco hard `MAX_OPS = 65,536`) | **`400 – 600` ops** total (`Ribbon ~180`, `Inspector ~220`, `Stencil/Slide Rail ~60`, `ZoomStatusBar ~45`). |
| **Open Popover Scene Ops** | Separate `Ctx::popup` window budget | **`60 – 140` ops** (0 ops in main window when closed). |
| **Chrome Atlas Pages** | `<= 7` of `MAX_ATLAS_PAGES = 32` | Atlas pages are keyed by `(font_id, size)` (weights share a page): pin `font::ICONS` to `14 / 16 / 20 pt` (3 pages), `font::SANS` to `11 / 13 / 15 pt` (`XS`/`SM`/`MD`, covering dense chrome + standard Pergola `Menu`/`Dialog`/`TextField`; `10 pt` `XXS` captions banned, 3 pages), and `font::MONO` to `13 pt` (1 page) = **7 pages total**, leaving 25 pages for document fonts. |
| **Swatch / Table Grid Ops** | 1 op per cell | Direct `Node::Rect` emission in `ColorSwatchGrid` & `GridSizePicker` — **never `Button` widgets** inside grids. |
| **Vector Preview Path Uploads** | `0 B/frame` on idle/hover | Pre-built cached `Arc<FillParams>` / `Shape` per stencil, layout, arrowhead, and chart thumbnail (`Arc::ptr_eq` fast path in `pergola/src/surface.rs:949-968`). Plain `Node::Rect` / `Node::Path` (1× cost) for stroke-weight and dash previews. |
| **Scrollable Docks & Inspectors** | Zero silent section drops | Every dock/inspector uses `ScrollView` or `VirtualList` (only visible items emit scene nodes). |
| **Code Safety & Licensing** | Zero violations | Zero `unsafe`, zero non-test `.unwrap()`/`.expect()`/`panic!`, zero non-permissive deps (`scripts/licence-audit.py`), zero format parsers in `officina-chrome` or app binaries (`cargo tree -e normal`). |

---

## 8. Wave-by-Wave Implementation & Verification Plan

### UI Wave 1 — Foundation (`pergola/` + `officina-chrome/`)
1. **Track 1A (`pergola/`):**
   - Expand `pergola/src/widgets/phosphor.rs` (~76 → ~180 verified Regular icons) + `ALL` table + deterministic `swash` `cmap` test against `fonts/phosphor/Phosphor.ttf` + visual glyph-sheet smoke test.
   - Backward-compatible extensions to `Button`, `MenuButton` / `PanelButton` (`.side(popup::Side)`, `.align`, `.tooltip`), `Segmented`, `Tabs`, plus Pergola core `InteractionState::viewport` + `App::set_viewport` (for `Ctx::tooltip` edge clamping/flipping) and core double-click tracking (`<= 350 ms`, `<= 4 px` via `App::now_ms` + `Ctx::on_double_click`).
   - New generic widgets: `SplitButton`, `ColorWell` + `ColorSwatchGrid`, `Stepper`, `VisualPickerGrid` / `PickerCard`.
   - Unit & headless render tests in `pergola` covering Light + Dark themes, keyboard navigation, op-count ceilings, and zero regressions on existing `pergola` tests.
2. **Track 1B (`officina-chrome/`):**
   - Create `officina-chrome` crate depending strictly on `pergola` + `officina-core`.
   - Implement `OfficinaRibbon`, `FontCluster`, `ParagraphCluster`, `FillStrokePanel`, `StrokePreviewPicker`, `ArrowheadPicker`, `GridSizePicker`, `BorderZonePicker`, `AlignDistributeGrid`, `ThemePaletteCard`, `ZoomStatusBar`, `InspectorShell`, and `CommandPalette`.
   - Headless tests verifying `1280 × 720` layout bounds, Ribbon fold/unfold (`72 ↔ 32 px`), priority overflow, Light/Dark token flip, op budget (`< 600` persistent ops), and `licence-audit.py` + `cargo tree` parser-free check.

### UI Wave 2 — Parallel App Migrations (4 Independent Tracks)
All four apps migrate simultaneously onto `officina-chrome` while preserving 100% of existing `Cmd` variants, keyboard shortcuts, and document/interop behavior:
- **Track 2A (`atrium-diagram`):** 5-tab Ribbon, 3-col vector Stencil Grid (`164 px`), scrollable tabbed visual Inspector (`248 px`, collapsed when unselected), toggleable rulers (off by default), unified `28 px` bottom Page-Tabs + ZoomStatusBar, accent-overload removal.
- **Track 2B (`atrium-slides`):** 5-tab Ribbon + `Present` primary CTA, Visual Layout/Shape/Theme pickers, `164 px` Slide Rail, tabbed Inspector, ZoomStatusBar + Notes toggle.
- **Track 2C (`atrium-write`):** 6-tab Ribbon + contextual `[Table]`/`[Image]`, `8×6` `GridSizePicker`, Visual Style/Margin/Wrap pickers, collapsible Inspector retiring stacked `96–144 px` sub-bars, ZoomStatusBar.
- **Track 2D (`atrium-sheets`):** 6-tab Ribbon surfacing direct formatting, `BorderZonePicker`, Number Format pills, Chart/CondFmt/Sparkline visual galleries, editable `fx` Formula Bar, move 14 bottom-hijack bars to popovers/Inspector, ZoomStatusBar.

*Regression & Invariant Gate per app:* Every app adds headless `1280 × 720` geometry & op-budget tests asserting: (a) default canvas area `>= 75.0%` (`>= 691,200 px²`), (b) zero widget overlap or right/bottom clipping at `1280 × 720`, (c) `<= 1` `accent_fill` control in default state, (d) persistent chrome `< 600` ops, and (e) all existing domain/editing/undo/interop tests pass.

### UI Wave 3 — Live FreeBSD 16 `arm64` HVF Visual Gate
- Cross-build all 4 apps + `officina-convert` for `aarch64-unknown-freebsd`, boot a disposable FreeBSD 16 `arm64` HVF Vaahana VM, and capture `1280 × 720` live `frescod` screenshots (Light & Dark themes, unselected + selected + open visual popover) for **Write, Sheets, Slides, and Diagram**, plus the Phosphor glyph verification sheet.
- Visually inspect every screenshot against before-overhaul captures to confirm crisp vector iconography, balanced spacing, zero text truncation/collision, and clean `PSCI SYSTEM_OFF` teardown + disposable disk cleanup.
