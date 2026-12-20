#!/bin/sh
# diagram-vm-check.sh: end-to-end FreeBSD 16 arm64 HVF Vaahana VM gate for
# Officina Diagram (docs/spec/officina-diagram.md §9, AGENTS.md).
#
# Runs host cross-build + parser-in-core symbol audit, stages stripped FreeBSD
# binaries and fixtures onto a fresh APFS `cp -c` disposable clone via a
# read-only VirtIO stage tar (never execve off a host share), verifies:
#   1. Capsicum-sandboxed `officina-convert` on .vsdx, .vssx, .vsdm (inert VBA
#      preserved), .vdx (inert <VBProjectData> reported), .vsd v11 binary OLE2
#      (LZSS-compressed + inert VBA storage reported), .odg, .drawio
#      (compressed multi-page mxfile), .svg, .mmd (Mermaid), and .dot (Graphviz DOT);
#   2. Adversarial hostile inputs rejected cleanly (zip bomb, XML DTD, SVG
#      <use> billion-laughs);
#   3. Cross-compiled `officina-diagram` unit/D1/D2/layout_tests/fields_and_code_tests/
#      pro_vector_tests/wave6_engine_tests + release `scale_bench` test binaries natively on FreeBSD 16 arm64;
#   4. Headless `frescod` + `atrium-diagram` live smoke render (1280x720) of a
#      rich Wave 6 2-page architecture diagram (visible bottom Page Tabs +
#      Status Bar + Canvas Mini-map, live Data Graphics: DataBar 82% on Atrium
#      Ingress, green Check IconSet on Laminar Core, TextCallout pill on Tessera
#      Store, live <fld> Architectural Dimension Line above the Swimlane using
#      DIMFORMAT(...), live <fld> background title block, QuickStyle theme-matrix
#      shape resolved against theme1.xml, Swimlane container, linear gradients,
#      orthogonal & curved connectors with arrowheads & line jump, rotated 20°
#      semi-transparent embedded PNG badge via ATRIUM_CORE_TEXTURE_XF, Shape Data)
#      + PNG evidence (>= 16 distinct colors);
#   5. Clean PSCI SYSTEM_OFF poweroff and `disposable-vm-cleanup.py` disk removal.
#
# Usage:
#   sh scripts/diagram-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN   default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI  default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW      default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT       default: <repo>/sysroot
#   VAAHANA_LOCK  default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR  default: <repo>/scratch/diagram-vm-gate
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,24p' "$0"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

ARCH=aarch64
RUST_TARGET=aarch64-unknown-freebsd
SYSROOT="${SYSROOT:-$ROOT/sysroot}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/diagram-vm-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
if [ ! -x "$LLVM_NM" ]; then
    LLVM_NM="$(command -v nm || true)"
fi

# 40 checks:
#   1 prereqs + 1 parser-in-core symbol check + 1 host portcullis opens & app_manifests check
#   + 15 Capsicum converter round-trips (vsdx, vsdx-richtext, vssx, vsdm, vdx, vsd, odg, odg-hostile-link, drawio, svg, mmd, dot, puml, d2, excalidraw)
#   + 3 adversarial converter checks (zipbomb, dtd, svg-use-bomb)
#   + 15 FreeBSD guest test suites (officina-diagram unit, d1_tests, d2_tests, layout_tests, fields_and_code_tests, pro_vector_tests, wave6_engine_tests, wave7_tests, wave8_tests, wave9_tests, wave10_tests, wave11_tests, wave13_tests, release scale_bench, plus officina-pdf --lib diagram)
#   + 2 headless frescod + atrium-diagram smoke render & host PNG verification (>= 16 colors, incl. amber review comment pin & cyan dashed page guides)
#   + 1 PSCI SYSTEM_OFF poweroff + 1 disposable clone cleanup
gate_begin diagram-vm-check 40

[ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing: $LLVM_STRIP"
[ -n "$LLVM_NM" ] && [ -x "$LLVM_NM" ] || gate_abort "llvm-nm / nm missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, nm)"

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/officina-convert" && cargo build --offline --release --target "$RUST_TARGET" --bin officina-convert) \
        || gate_abort "cross-build officina-convert ($RUST_TARGET)"
    (cd "$ROOT/atrium-diagram" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-diagram) \
        || gate_abort "cross-build atrium-diagram ($RUST_TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$RUST_TARGET" --bin frescod) \
        || gate_abort "cross-build frescod ($RUST_TARGET)"
    (cd "$ROOT/officina-diagram" && cargo test --offline --no-run --features png --target "$RUST_TARGET" --lib --test d1_tests --test d2_tests --test layout_tests --test fields_and_code_tests --test pro_vector_tests --test wave6_engine_tests --test wave7_tests --test wave8_tests --test wave9_tests --test wave10_tests --test wave11_tests --test wave13_tests --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-diagram-tests.json") \
        || gate_abort "cross-build officina-diagram tests ($RUST_TARGET)"
    (cd "$ROOT/officina-diagram" && cargo test --offline --release --no-run --features png --target "$RUST_TARGET" --test scale_bench --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-diagram-scale-bench.json") \
        || gate_abort "cross-build officina-diagram release scale_bench ($RUST_TARGET)"
    (cd "$ROOT/officina-pdf" && cargo test --offline --no-run --target "$RUST_TARGET" --lib --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-pdf-tests.json") \
        || gate_abort "cross-build officina-pdf tests ($RUST_TARGET)"
fi

CONVERT_BIN="$ROOT/officina-convert/target/$RUST_TARGET/release/officina-convert"
APP_BIN="$ROOT/atrium-diagram/target/$RUST_TARGET/release/atrium-diagram"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
TESTS_JSON="$EVIDENCE_DIR/officina-diagram-tests.json"
SCALE_JSON="$EVIDENCE_DIR/officina-diagram-scale-bench.json"
PDF_TESTS_JSON="$EVIDENCE_DIR/officina-pdf-tests.json"

[ -f "$CONVERT_BIN" ] || gate_abort "missing $CONVERT_BIN"
[ -f "$APP_BIN" ] || gate_abort "missing $APP_BIN"
[ -f "$FRESCOD_BIN" ] || gate_abort "missing $FRESCOD_BIN"
[ -f "$TESTS_JSON" ] || gate_abort "missing $TESTS_JSON (run without --skip-build)"
[ -f "$SCALE_JSON" ] || gate_abort "missing $SCALE_JSON (run without --skip-build)"
[ -f "$PDF_TESTS_JSON" ] || gate_abort "missing $PDF_TESTS_JSON (run without --skip-build)"

# Host check 2: parser-in-core symbol & string audit on release `atrium-diagram`,
# positive-controlled on release `officina-convert` (AGENTS.md: positive-control every probe).
FORBIDDEN_RE='quick_xml::|roxmltree::|usvg::|navigator_svg::|navigator_image::|excalidraw::read::|odg::read::'
probe_parsers() {
    _bin="$1"
    "$LLVM_NM" -C --defined-only "$_bin" 2>/dev/null | grep -E "$FORBIDDEN_RE" | head -n 5 || true
    strings -a "$_bin" 2>/dev/null | grep -E "$FORBIDDEN_RE" | head -n 5 || true
}
POS_HITS="$(probe_parsers "$CONVERT_BIN")"
APP_HITS="$(probe_parsers "$APP_BIN")"
if [ -z "$POS_HITS" ]; then
    bad "parser-in-core audit: positive control failed (probe did not fire on $CONVERT_BIN)"
elif [ -z "$APP_HITS" ]; then
    ok "parser-in-core audit: positive control fired on officina-convert; zero XML/SVG/image parser symbols in release atrium-diagram"
else
    bad "parser-in-core audit: forbidden parser symbols found in $APP_BIN ($APP_HITS)"
fi

# Host check 3: Portcullis opens & app manifests (backup/restore Cargo.lock so zero lockfile drift).
PORTCULLIS_LOCK_BAK="$EVIDENCE_DIR/portcullis.Cargo.lock.bak.$$"
cp -p "$ROOT/portcullis/Cargo.lock" "$PORTCULLIS_LOCK_BAK" || gate_abort "backup portcullis/Cargo.lock"
restore_portcullis_lock() {
    if [ -f "$PORTCULLIS_LOCK_BAK" ]; then
        cp -p "$PORTCULLIS_LOCK_BAK" "$ROOT/portcullis/Cargo.lock" || true
        rm -f "$PORTCULLIS_LOCK_BAK"
    fi
}
trap restore_portcullis_lock EXIT INT TERM
if (cd "$ROOT/portcullis" && cargo test --offline -p portcullis-policy -- opens > "$EVIDENCE_DIR/host_portcullis_opens.log" 2>&1) \
    && (cd "$ROOT/portcullis" && cargo test --offline -p portcullis-toml --test app_manifests > "$EVIDENCE_DIR/host_portcullis_manifests.log" 2>&1); then
    restore_portcullis_lock
    trap - EXIT INT TERM
    ok "host_portcullis_opens_and_manifests (portcullis-policy opens + portcullis-toml app_manifests, zero lockfile drift)"
else
    restore_portcullis_lock
    trap - EXIT INT TERM
    bad "host_portcullis_opens_and_manifests (see $EVIDENCE_DIR/host_portcullis_*.log)"
fi

RESULTS_FILE="$EVIDENCE_DIR/diagram-gate-results.tsv"
rm -f "$RESULTS_FILE"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$CONVERT_BIN" "$APP_BIN" "$FRESCOD_BIN" "$TESTS_JSON" "$SCALE_JSON" "$PDF_TESTS_JSON" "$RESULTS_FILE" <<'PY'
import base64
import fcntl
import io
import json
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.parse
import zipfile
import zlib

(
    ROOT,
    VAAHANA,
    UEFI,
    BASE_RAW,
    LOCK_PATH,
    EVIDENCE_DIR,
    LLVM_STRIP,
    CONVERT_BIN,
    APP_BIN,
    FRESCOD_BIN,
    TESTS_JSON,
    SCALE_JSON,
    PDF_TESTS_JSON,
    RESULTS_FILE,
) = sys.argv[1:15]

VM_DIR = os.path.dirname(os.path.abspath(BASE_RAW))
RUN_RAW_NAME = f"diagram-gate-arm64-{os.getpid()}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"diagram-gate-stage-arm64-{os.getpid()}.tar")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "diagram-vm-serial.log")
SHOT_PNG = os.path.join(EVIDENCE_DIR, "atrium-diagram-vm.png")


def load_test_artifacts(json_path):
    exes = {}
    with open(json_path) as f:
        for line in f:
            try:
                m = json.loads(line)
            except Exception:
                continue
            if m.get("reason") != "compiler-artifact":
                continue
            tgt = m.get("target", {})
            kinds = tgt.get("kind", [])
            name = tgt.get("name", "")
            is_test = m.get("profile", {}).get("test", False)
            ex = m.get("executable")
            if ex and is_test:
                kind = "lib" if any(k in ("lib", "rlib") for k in kinds) else (kinds[0] if kinds else "other")
                exes[(kind, name)] = ex
    return exes


def make_badge_png_bytes(w=192, h=96):
    """Synthesizes an 8-bit 2x HiDPI RGBA PNG badge with anti-aliased outer/inner rounded-rect SDF."""
    def png_chunk(ctype, data):
        crc = zlib.crc32(ctype + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + ctype + data + struct.pack(">I", crc)

    hx = w * 0.5
    hy = h * 0.5
    r_rad = 16.0
    bw = 6.0
    rb, gb, bb, ab = 15.0, 118.0, 110.0, 230.0
    raw = bytearray()
    for y in range(h):
        raw.append(0)  # filter type 0 (None)
        for x in range(w):
            # Rounded-rect SDF with smooth 1-texel outer & inner border anti-aliasing.
            qx = abs(x + 0.5 - hx) - (hx - r_rad)
            qy = abs(y + 0.5 - hy) - (hy - r_rad)
            sd = math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - r_rad
            outer_cov = max(0.0, min(1.0, 0.5 - sd))
            if outer_cov <= 0.0:
                raw.extend((0, 0, 0, 0))
                continue
            border_t = max(0.0, min(1.0, sd + bw + 0.5))
            if 32 <= y <= 63 and 24 <= x <= w - 25:
                ri, gi, bi, ai = 245.0, 158.0, 11.0, 210.0  # translucent amber emblem band
            else:
                ri, gi, bi, ai = 20.0, 184.0, 166.0, 175.0  # semi-transparent teal fill (~69% alpha)
            a_mix = ai * (1.0 - border_t) + ab * border_t
            if a_mix > 0.0:
                r_mix = (ri * ai * (1.0 - border_t) + rb * ab * border_t) / a_mix
                g_mix = (gi * ai * (1.0 - border_t) + gb * ab * border_t) / a_mix
                b_mix = (bi * ai * (1.0 - border_t) + bb * ab * border_t) / a_mix
            else:
                r_mix = g_mix = b_mix = 0.0
            raw.extend((
                int(round(r_mix)),
                int(round(g_mix)),
                int(round(b_mix)),
                int(round(a_mix * outer_cov)),
            ))
    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + png_chunk(b"IEND", b"")
    )


def make_vsdx_richtext_bytes():
    """Builds a Wave 12/13 VSDX fixture with multi-run <cp>/<pp> bold/italic/bullets, Master Del=\"1\", and NURBSTo."""
    ns = "http://schemas.microsoft.com/office/visio/2012/main"
    ns_r = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    ns_pr = "http://schemas.openxmlformats.org/package/2006/relationships"
    ns_ct = "http://schemas.openxmlformats.org/package/2006/content-types"
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr(
            "[Content_Types].xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Types xmlns="{ns_ct}">'
            f'<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            f'<Default Extension="xml" ContentType="application/xml"/>'
            f'<Override PartName="/visio/document.xml" ContentType="application/vnd.ms-visio.drawing.main+xml"/>'
            f'<Override PartName="/visio/masters/masters.xml" ContentType="application/vnd.ms-visio.masters+xml"/>'
            f'<Override PartName="/visio/masters/master1.xml" ContentType="application/vnd.ms-visio.master+xml"/>'
            f'<Override PartName="/visio/pages/pages.xml" ContentType="application/vnd.ms-visio.pages+xml"/>'
            f'<Override PartName="/visio/pages/page1.xml" ContentType="application/vnd.ms-visio.page+xml"/>'
            f"</Types>",
        )
        z.writestr(
            "_rels/.rels",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Relationships xmlns="{ns_pr}">'
            f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/>'
            f"</Relationships>",
        )
        z.writestr(
            "visio/document.xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<VisioDocument xmlns="{ns}" xmlns:r="{ns_r}"/>',
        )
        z.writestr(
            "visio/_rels/document.xml.rels",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Relationships xmlns="{ns_pr}">'
            f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/masters" Target="masters/masters.xml"/>'
            f'<Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/>'
            f"</Relationships>",
        )
        z.writestr(
            "visio/masters/masters.xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Masters xmlns="{ns}" xmlns:r="{ns_r}">'
            f'<Master ID="1" Name="RichCard" NameU="RichCard" UniqueID="{{22222222-2222-2222-2222-222222222222}}">'
            f'<Rel r:id="rId1"/></Master></Masters>',
        )
        z.writestr(
            "visio/masters/_rels/masters.xml.rels",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Relationships xmlns="{ns_pr}">'
            f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/master" Target="master1.xml"/>'
            f"</Relationships>",
        )
        z.writestr(
            "visio/masters/master1.xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<MasterContents xmlns="{ns}"><Shapes>'
            f'<Shape ID="1" Name="RichCard" Type="Shape">'
            f'<Cell N="PinX" V="2"/><Cell N="PinY" V="2"/><Cell N="Width" V="3"/><Cell N="Height" V="1.5"/>'
            f'<Cell N="LocPinX" V="1.5"/><Cell N="LocPinY" V="0.75"/>'
            f'<Section N="Geometry" IX="0">'
            f'<Row T="RelMoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
            f'<Row T="RelLineTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="0"/></Row>'
            f'<Row T="RelLineTo" IX="3"><Cell N="X" V="1"/><Cell N="Y" V="1"/></Row>'
            f'<Row T="RelLineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row>'
            f'<Row T="RelLineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
            f"</Section>"
            f'<Section N="Geometry" IX="1">'
            f'<Row T="RelMoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0.5"/></Row>'
            f'<Row T="RelLineTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="0.5"/></Row>'
            f"</Section>"
            f"</Shape></Shapes></MasterContents>",
        )
        z.writestr(
            "visio/pages/pages.xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Pages xmlns="{ns}" xmlns:r="{ns_r}">'
            f'<Page ID="0" Name="RichTextPage">'
            f'<PageSheet><Cell N="PageWidth" V="11"/><Cell N="PageHeight" V="8.5"/></PageSheet>'
            f'<Rel r:id="rId1"/></Page></Pages>',
        )
        z.writestr(
            "visio/pages/_rels/pages.xml.rels",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Relationships xmlns="{ns_pr}">'
            f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/>'
            f"</Relationships>",
        )
        z.writestr(
            "visio/pages/page1.xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<PageContents xmlns="{ns}" xmlns:r="{ns_r}"><Shapes>'
            # Instance of Master 1 suppressing Geometry IX="1" via Del="1" + multi-run <cp>/<pp> bold/italic/bullets.
            f'<Shape ID="10" Name="RichCard.10" Type="Shape" Master="1">'
            f'<Cell N="PinX" V="3.0"/><Cell N="PinY" V="5.0"/><Cell N="Width" V="3.2"/><Cell N="Height" V="1.6"/>'
            f'<Cell N="LocPinX" V="1.6"/><Cell N="LocPinY" V="0.8"/>'
            f'<Section N="Geometry" IX="1" Del="1"/>'
            f'<Section N="Character">'
            f'<Row IX="0"><Cell N="Font" V="IBM Plex Sans"/><Cell N="Size" V="0.1389"/><Cell N="Style" V="0"/><Cell N="Color" V="#111827"/></Row>'
            f'<Row IX="1"><Cell N="Font" V="IBM Plex Sans"/><Cell N="Size" V="0.1389"/><Cell N="Style" V="1"/><Cell N="Color" V="#1D4ED8"/></Row>'
            f'<Row IX="2"><Cell N="Font" V="IBM Plex Sans"/><Cell N="Size" V="0.1389"/><Cell N="Style" V="2"/><Cell N="Color" V="#0F172A"/></Row>'
            f"</Section>"
            f'<Section N="Paragraph">'
            f'<Row IX="0"><Cell N="HorzAlign" V="0"/><Cell N="Bullet" V="1"/><Cell N="BulletStr" V="&#x2022;"/></Row>'
            f'<Row IX="1"><Cell N="HorzAlign" V="1"/><Cell N="Bullet" V="0"/></Row>'
            f"</Section>"
            f'<Text><pp IX="0"/><cp IX="1"/>Bold bullet<cp IX="0"/> item&#10;<pp IX="1"/><cp IX="2"/>Italic summary</Text>'
            f"</Shape>"
            # NURBSTo spline curve shape.
            f'<Shape ID="11" Name="NurbsCurve" Type="Shape">'
            f'<Cell N="PinX" V="7.5"/><Cell N="PinY" V="5.0"/><Cell N="Width" V="2.5"/><Cell N="Height" V="1.2"/>'
            f'<Cell N="LocPinX" V="1.25"/><Cell N="LocPinY" V="0.6"/>'
            f'<Cell N="LineColor" V="#2563EB"/><Cell N="LineWeight" V="0.02"/>'
            f'<Section N="Geometry" IX="0">'
            f'<Cell N="NoFill" V="1"/>'
            f'<Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
            f'<Row T="NURBSTo" IX="2">'
            f'<Cell N="X" V="2.5"/><Cell N="Y" V="1.2"/>'
            f'<Cell N="A" V="1"/><Cell N="B" V="1"/><Cell N="C" V="0"/><Cell N="D" V="1"/>'
            f'<Cell N="E" V="0" F="NURBS(1,3,0,0,0.6,1.1,0.33,1,1.9,0.1,0.67,1)"/>'
            f"</Row>"
            f"</Section>"
            f"</Shape>"
            f"</Shapes></PageContents>",
        )
    return buf.getvalue()


def make_vsdx_bytes(kind="vsdx", include_vba=False):
    ns = "http://schemas.microsoft.com/office/visio/2012/main"
    ns_r = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
    ns_pr = "http://schemas.openxmlformats.org/package/2006/relationships"
    ns_ct = "http://schemas.openxmlformats.org/package/2006/content-types"
    ct_map = {
        "vsdx": "application/vnd.ms-visio.drawing.main+xml",
        "vssx": "application/vnd.ms-visio.stencil.main+xml",
        "vsdm": "application/vnd.ms-visio.drawing.macroEnabled.main+xml",
    }
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as z:
        ct_extra = ""
        if kind == "vssx":
            ct_extra += (
                '<Override PartName="/visio/masters/masters.xml" ContentType="application/vnd.ms-visio.masters+xml"/>'
                '<Override PartName="/visio/masters/master1.xml" ContentType="application/vnd.ms-visio.master+xml"/>'
            )
        else:
            ct_extra += (
                '<Default Extension="png" ContentType="image/png"/>'
                '<Override PartName="/visio/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>'
                '<Override PartName="/visio/pages/pages.xml" ContentType="application/vnd.ms-visio.pages+xml"/>'
                '<Override PartName="/visio/pages/page1.xml" ContentType="application/vnd.ms-visio.page+xml"/>'
                '<Override PartName="/visio/pages/page2.xml" ContentType="application/vnd.ms-visio.page+xml"/>'
                '<Override PartName="/visio/comments.xml" ContentType="application/vnd.ms-visio.comments+xml"/>'
            )
        if include_vba:
            ct_extra += '<Override PartName="/visio/vbaProject.bin" ContentType="application/vnd.ms-office.vbaProject"/>'
        z.writestr(
            "[Content_Types].xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Types xmlns="{ns_ct}">'
            f'<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            f'<Default Extension="xml" ContentType="application/xml"/>'
            f'<Override PartName="/visio/document.xml" ContentType="{ct_map[kind]}"/>'
            f"{ct_extra}</Types>",
        )
        z.writestr(
            "_rels/.rels",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Relationships xmlns="{ns_pr}">'
            f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/document" Target="visio/document.xml"/>'
            f"</Relationships>",
        )
        z.writestr(
            "visio/document.xml",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<VisioDocument xmlns="{ns}" xmlns:r="{ns_r}"/>',
        )
        doc_rels = []
        if kind == "vssx":
            doc_rels.append(
                '<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/masters" Target="masters/masters.xml"/>'
            )
            z.writestr(
                "visio/masters/masters.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<Masters xmlns="{ns}" xmlns:r="{ns_r}">'
                f'<Master ID="1" Name="GateBox" NameU="GateBox" UniqueID="{{11111111-1111-1111-1111-111111111111}}">'
                f'<Rel r:id="rId1"/></Master></Masters>',
            )
            z.writestr(
                "visio/masters/_rels/masters.xml.rels",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<Relationships xmlns="{ns_pr}">'
                f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/master" Target="master1.xml"/>'
                f"</Relationships>",
            )
            z.writestr(
                "visio/masters/master1.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<MasterContents xmlns="{ns}"><Shapes>'
                f'<Shape ID="1" Name="GateBox" Type="Shape">'
                f'<Cell N="PinX" V="1"/><Cell N="PinY" V="1"/><Cell N="Width" V="2"/><Cell N="Height" V="1"/>'
                f'<Cell N="LocPinX" V="1"/><Cell N="LocPinY" V="0.5"/>'
                f'<Section N="Geometry" IX="0">'
                f'<Row T="RelMoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                f'<Row T="RelLineTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="0"/></Row>'
                f'<Row T="RelLineTo" IX="3"><Cell N="X" V="1"/><Cell N="Y" V="1"/></Row>'
                f'<Row T="RelLineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row>'
                f'<Row T="RelLineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                f"</Section></Shape></Shapes></MasterContents>",
            )
        else:
            doc_rels.append(
                '<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/pages" Target="pages/pages.xml"/>'
            )
            doc_rels.append(
                '<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>'
            )
            doc_rels.append(
                '<Relationship Id="rId3" Type="http://schemas.microsoft.com/visio/2010/relationships/comments" Target="comments.xml"/>'
            )
            z.writestr(
                "visio/comments.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<Comments xmlns="{ns}" xml:space="preserve">'
                f'<Authors><AuthorEntry ID="1" Name="Reviewer" Initials="RV"/></Authors>'
                f'<CommentList>'
                f'<CommentEntry ID="1" AuthorID="1" PageID="0" ShapeID="2" CreateDate="2026-12-02T12:00:00Z" Done="0" X="2.4" Y="5.1">Verify failover path</CommentEntry>'
                f'</CommentList></Comments>',
            )
            z.writestr(
                "visio/theme/theme1.xml",
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="AtriumWave4">'
                '<a:themeElements><a:clrScheme name="AtriumWave4">'
                '<a:dk1><a:srgbClr val="111827"/></a:dk1>'
                '<a:lt1><a:srgbClr val="FFFFFF"/></a:lt1>'
                '<a:dk2><a:srgbClr val="334155"/></a:dk2>'
                '<a:lt2><a:srgbClr val="F1F5F9"/></a:lt2>'
                '<a:accent1><a:srgbClr val="2563EB"/></a:accent1>'
                '<a:accent2><a:srgbClr val="EA580C"/></a:accent2>'
                '<a:accent3><a:srgbClr val="16A34A"/></a:accent3>'
                '<a:accent4><a:srgbClr val="D97706"/></a:accent4>'
                '<a:accent5><a:srgbClr val="7C3AED"/></a:accent5>'
                '<a:accent6><a:srgbClr val="0891B2"/></a:accent6>'
                '<a:hlink><a:srgbClr val="1D4ED8"/></a:hlink>'
                '<a:folHlink><a:srgbClr val="6D28D9"/></a:folHlink>'
                "</a:clrScheme></a:themeElements></a:theme>",
            )
            z.writestr(
                "visio/pages/pages.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<Pages xmlns="{ns}" xmlns:r="{ns_r}">'
                f'<Page ID="0" Name="Architecture" BackPage="1">'
                f'<PageSheet><Cell N="PageWidth" V="11"/><Cell N="PageHeight" V="8.5"/>'
                f'<Cell N="LineJumpCode" V="1"/><Cell N="LineJumpStyle" V="0"/></PageSheet>'
                f'<Rel r:id="rId1"/></Page>'
                f'<Page ID="1" Name="TitleBlock" Background="1">'
                f'<PageSheet><Cell N="PageWidth" V="11"/><Cell N="PageHeight" V="8.5"/></PageSheet>'
                f'<Rel r:id="rId2"/></Page>'
                f"</Pages>",
            )
            z.writestr(
                "visio/pages/_rels/pages.xml.rels",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<Relationships xmlns="{ns_pr}">'
                f'<Relationship Id="rId1" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page1.xml"/>'
                f'<Relationship Id="rId2" Type="http://schemas.microsoft.com/visio/2010/relationships/page" Target="page2.xml"/>'
                f"</Relationships>",
            )
            rect_geom = (
                '<Section N="Geometry" IX="0">'
                '<Row T="RelMoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                '<Row T="RelLineTo" IX="2"><Cell N="X" V="1"/><Cell N="Y" V="0"/></Row>'
                '<Row T="RelLineTo" IX="3"><Cell N="X" V="1"/><Cell N="Y" V="1"/></Row>'
                '<Row T="RelLineTo" IX="4"><Cell N="X" V="0"/><Cell N="Y" V="1"/></Row>'
                '<Row T="RelLineTo" IX="5"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                "</Section>"
            )
            z.writestr(
                "visio/pages/page1.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<PageContents xmlns="{ns}" xmlns:r="{ns_r}"><Shapes>'
                # Swimlane / Container box enclosing the architecture flow.
                f'<Shape ID="1" Name="PlatformSwimlane" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="4.4"/><Cell N="Width" V="9.4"/><Cell N="Height" V="6.2"/>'
                f'<Cell N="LocPinX" V="4.7"/><Cell N="LocPinY" V="3.1"/>'
                f'<Cell N="FillForegnd" V="#F1F5F9"/><Cell N="LineColor" V="#64748B"/><Cell N="LineWeight" V="0.018"/>'
                f'<Section N="User"><Row N="msvStructureType"><Cell N="Value" V="Container" U="STR"/></Row></Section>'
                f'<Section N="Property"><Row N="Domain"><Cell N="Label" V="Domain" U="STR"/><Cell N="Value" V="Atrium Core" U="STR"/></Row></Section>'
                f"{rect_geom}</Shape>"
                # Linear-gradient Ingress box with Shape Data properties + live DataBar (82%).
                f'<Shape ID="2" Name="Ingress" Type="Shape">'
                f'<Cell N="PinX" V="2.4"/><Cell N="PinY" V="4.4"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.1"/>'
                f'<Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.55"/>'
                f'<Cell N="FillForegnd" V="#2563EB"/><Cell N="FillGradientEnabled" V="1"/>'
                f'<Cell N="FillGradientDir" V="0"/><Cell N="FillGradientAngle" V="1.5708"/>'
                f'<Cell N="LineColor" V="#1E3A8A"/><Cell N="LineWeight" V="0.02"/>'
                f'<Section N="FillGradient" IX="0">'
                f'<Row IX="1"><Cell N="GradientStopColor" V="#DBEAFE"/><Cell N="GradientStopPosition" V="0"/></Row>'
                f'<Row IX="2"><Cell N="GradientStopColor" V="#2563EB"/><Cell N="GradientStopPosition" V="1"/></Row>'
                f"</Section>"
                f'<Section N="User"><Row N="AtriumDataGraphic"><Cell N="Value" V="v1;bar|Load|0|100|r:10b981ff" U="STR"/></Row></Section>'
                f'<Section N="Property">'
                f'<Row N="Tier"><Cell N="Label" V="Tier" U="STR"/><Cell N="Value" V="Edge" U="STR"/></Row>'
                f'<Row N="Owner"><Cell N="Label" V="Owner" U="STR"/><Cell N="Value" V="Network" U="STR"/></Row>'
                f'<Row N="Load"><Cell N="Label" V="Load" U="STR"/><Cell N="Value" V="82%" U="STR"/></Row>'
                f"</Section>"
                f"{rect_geom}<Text>Atrium Ingress</Text></Shape>"
                # Linear-gradient Tessera Store box with live TextCallout pill ("Tier: CAS").
                f'<Shape ID="3" Name="TesseraStore" Type="Shape">'
                f'<Cell N="PinX" V="8.6"/><Cell N="PinY" V="4.4"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.1"/>'
                f'<Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.55"/>'
                f'<Cell N="FillForegnd" V="#D97706"/><Cell N="FillGradientEnabled" V="1"/>'
                f'<Cell N="FillGradientDir" V="0"/><Cell N="FillGradientAngle" V="1.5708"/>'
                f'<Cell N="LineColor" V="#92400E"/><Cell N="LineWeight" V="0.02"/>'
                f'<Section N="FillGradient" IX="0">'
                f'<Row IX="1"><Cell N="GradientStopColor" V="#FEF3C7"/><Cell N="GradientStopPosition" V="0"/></Row>'
                f'<Row IX="2"><Cell N="GradientStopColor" V="#D97706"/><Cell N="GradientStopPosition" V="1"/></Row>'
                f"</Section>"
                f'<Section N="User"><Row N="AtriumDataGraphic"><Cell N="Value" V="v1;txt|Tier|Tier" U="STR"/></Row></Section>'
                f'<Section N="Property"><Row N="Tier"><Cell N="Label" V="Tier" U="STR"/><Cell N="Value" V="CAS" U="STR"/></Row></Section>'
                f"{rect_geom}<Text>Tessera Store</Text></Shape>"
                # Solid Emerald Laminar Core box with live green Check IconSet badge (Health=96 >= 80).
                f'<Shape ID="4" Name="LaminarCore" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="6.4"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.0"/>'
                f'<Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.5"/>'
                f'<Cell N="FillForegnd" V="#16A34A"/><Cell N="LineColor" V="#14532D"/><Cell N="LineWeight" V="0.02"/>'
                f'<Section N="User"><Row N="AtriumDataGraphic"><Cell N="Value" V="v1;ico|Health|50,80" U="STR"/></Row></Section>'
                f'<Section N="Property"><Row N="Health"><Cell N="Label" V="Health" U="STR"/><Cell N="Value" V="96" U="STR"/></Row></Section>'
                f"{rect_geom}<Text>Laminar Core</Text></Shape>"
                # Solid Rose Portcullis Audit box.
                f'<Shape ID="5" Name="PortcullisAudit" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="2.4"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.0"/>'
                f'<Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.5"/>'
                f'<Cell N="FillForegnd" V="#FFE4E6"/><Cell N="LineColor" V="#BE123C"/><Cell N="LineWeight" V="0.02"/>'
                f"{rect_geom}<Text>Portcullis Audit</Text></Shape>"
                # Orthogonal horizontal connector (EndArrow=4) crossed at (5.5, 4.4) for a visible line jump.
                f'<Shape ID="6" Name="DataPath" Type="Shape">'
                f'<Cell N="BeginX" V="3.5"/><Cell N="BeginY" V="4.4"/><Cell N="EndX" V="7.5"/><Cell N="EndY" V="4.4"/>'
                f'<Cell N="ObjType" V="2"/><Cell N="ShapeRouteStyle" V="1"/><Cell N="EndArrow" V="4"/>'
                f'<Cell N="LineColor" V="#1E293B"/><Cell N="LineWeight" V="0.025"/>'
                f'<Section N="Geometry" IX="0"><Cell N="NoFill" V="1"/>'
                f'<Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                f'<Row T="LineTo" IX="2"><Cell N="X" V="4.0"/><Cell N="Y" V="0"/></Row>'
                f"</Section></Shape>"
                # Orthogonal vertical connector (BeginArrow=13, EndArrow=4) crossing DataPath at (5.5, 4.4).
                f'<Shape ID="7" Name="PolicyPath" Type="Shape">'
                f'<Cell N="BeginX" V="5.5"/><Cell N="BeginY" V="5.9"/><Cell N="EndX" V="5.5"/><Cell N="EndY" V="2.9"/>'
                f'<Cell N="ObjType" V="2"/><Cell N="ShapeRouteStyle" V="1"/><Cell N="BeginArrow" V="13"/><Cell N="EndArrow" V="4"/>'
                f'<Cell N="LineColor" V="#1D4ED8"/><Cell N="LineWeight" V="0.025"/>'
                f'<Section N="Geometry" IX="0"><Cell N="NoFill" V="1"/>'
                f'<Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                f'<Row T="LineTo" IX="2"><Cell N="X" V="3.0"/><Cell N="Y" V="0"/></Row>'
                f"</Section></Shape>"
                # Curved connector (ConLineRouteExt=2, EndArrow=22) linking Ingress to Laminar Core.
                f'<Shape ID="8" Name="ControlCurve" Type="Shape">'
                f'<Cell N="PinX" V="2.4"/><Cell N="PinY" V="4.95"/><Cell N="LocPinX" V="0"/><Cell N="LocPinY" V="0"/>'
                f'<Cell N="Width" V="1"/><Cell N="Height" V="1"/><Cell N="Angle" V="0"/>'
                f'<Cell N="BeginX" V="2.4"/><Cell N="BeginY" V="4.95"/><Cell N="EndX" V="4.4"/><Cell N="EndY" V="6.4"/>'
                f'<Cell N="ObjType" V="2"/><Cell N="ConLineRouteExt" V="2"/><Cell N="EndArrow" V="22"/>'
                f'<Cell N="LineColor" V="#7C3AED"/><Cell N="LineWeight" V="0.022"/>'
                f'<Section N="Geometry" IX="0"><Cell N="NoFill" V="1"/>'
                f'<Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                f'<Row T="RelCubBezTo" IX="2"><Cell N="X" V="2.0"/><Cell N="Y" V="1.45"/>'
                f'<Cell N="A" V="0.0"/><Cell N="B" V="1.2"/><Cell N="C" V="0.9"/><Cell N="D" V="1.45"/></Row>'
                f"</Section></Shape>"
                # Rotated (20°) + semi-transparent embedded PNG badge exercising ATRIUM_CORE_TEXTURE_XF (Node::ImageXf).
                f'<Shape ID="9" Name="VerifiedBadge" Type="Foreign">'
                f'<Cell N="PinX" V="8.6"/><Cell N="PinY" V="6.5"/><Cell N="Width" V="1.6"/><Cell N="Height" V="0.8"/>'
                f'<Cell N="LocPinX" V="0.8"/><Cell N="LocPinY" V="0.4"/><Cell N="Angle" V="0.34906585"/>'
                f'<ForeignData><Rel r:id="rId1"/></ForeignData></Shape>'
                # Visio QuickStyle theme-matrix shape resolved against visio/theme/theme1.xml (accent5 violet + tint/shade).
                f'<Shape ID="10" Name="QuickStyleThemeBox" Type="Shape">'
                f'<Cell N="PinX" V="2.4"/><Cell N="PinY" V="6.5"/><Cell N="Width" V="2.1"/><Cell N="Height" V="0.85"/>'
                f'<Cell N="LocPinX" V="1.05"/><Cell N="LocPinY" V="0.425"/>'
                f'<Cell N="QuickStyleFillColor" V="5"/><Cell N="QuickStyleFillMatrix" V="3"/>'
                f'<Cell N="QuickStyleLineColor" V="5"/><Cell N="QuickStyleLineMatrix" V="3"/>'
                f'<Cell N="QuickStyleFontColor" V="101"/>'
                f'<Cell N="FillPattern" V="1"/>'
                f'<Cell N="FillForegnd" V="0" F="THEMEGUARD(THEMEVAL(&quot;FillColor&quot;))"/>'
                f'<Cell N="LineColor" V="0" F="THEMEGUARD(THEMEVAL(&quot;LineColor&quot;))"/>'
                f'<Cell N="LineWeight" V="0.02"/>'
                f"{rect_geom}<Text>QuickStyle Theme</Text></Shape>"
                # Wave 5 live Architectural Dimension Line above PlatformSwimlane (7.50 in live DIMFORMAT <fld> + double arrows + extension ticks).
                f'<Shape ID="11" Name="SwimlaneWidthDim" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="7.85"/><Cell N="Width" V="7.5"/><Cell N="Height" V="0"/>'
                f'<Cell N="LocPinX" V="3.75"/><Cell N="LocPinY" V="0"/><Cell N="Angle" V="0"/>'
                f'<Cell N="BeginX" V="1.75"/><Cell N="BeginY" V="7.55"/><Cell N="EndX" V="9.25"/><Cell N="EndY" V="7.55"/>'
                f'<Cell N="ObjType" V="0"/><Cell N="ShapeRouteStyle" V="2"/><Cell N="ConLineRouteExt" V="1"/>'
                f'<Cell N="BeginArrow" V="4"/><Cell N="EndArrow" V="4"/><Cell N="BeginArrowSize" V="2"/><Cell N="EndArrowSize" V="2"/>'
                f'<Cell N="LineColor" V="#0F172A"/><Cell N="LineWeight" V="0.015"/>'
                f'<Cell N="TextBkgnd" V="#FFFFFF"/>'
                f'<Cell N="TxtPinX" V="3.75"/><Cell N="TxtPinY" V="0"/><Cell N="TxtLocPinX" V="0.6"/><Cell N="TxtLocPinY" V="0.11"/>'
                f'<Cell N="TxtWidth" V="1.2"/><Cell N="TxtHeight" V="0.22"/>'
                f'<Section N="User">'
                f'<Row N="DimKind"><Cell N="Value" V="Horizontal" U="STR"/></Row>'
                f'<Row N="DimUnit"><Cell N="Value" V="Inches" U="STR"/></Row>'
                f'<Row N="DimOffset"><Cell N="Value" V="0.3"/></Row>'
                f"</Section>"
                f'<Section N="Field">'
                f'<Row IX="0"><Cell N="Value" V="STALE" F="DIMFORMAT(ABS(EndX-BeginX)*(IF(ThePage!DrawingScale&gt;0,ThePage!DrawingScale,1)/IF(ThePage!PageScale&gt;0,ThePage!PageScale,1)),User.DimUnit)" U="STR"/></Row>'
                f"</Section>"
                f'<Section N="Geometry" IX="0"><Cell N="NoFill" V="1"/>'
                f'<Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="0"/></Row>'
                f'<Row T="LineTo" IX="2"><Cell N="X" V="7.5"/><Cell N="Y" V="0"/></Row>'
                f"</Section>"
                f'<Section N="Geometry" IX="1"><Cell N="NoFill" V="1"/>'
                f'<Row T="MoveTo" IX="1"><Cell N="X" V="0"/><Cell N="Y" V="-0.27"/></Row>'
                f'<Row T="LineTo" IX="2"><Cell N="X" V="0"/><Cell N="Y" V="0.08"/></Row>'
                f'<Row T="MoveTo" IX="3"><Cell N="X" V="7.5"/><Cell N="Y" V="-0.27"/></Row>'
                f'<Row T="LineTo" IX="4"><Cell N="X" V="7.5"/><Cell N="Y" V="0.08"/></Row>'
                f"</Section>"
                f'<Text><fld IX="0"/></Text></Shape>'
                # Wave 9 persistent horizontal + vertical Page Guides (rendered on screen as subtle cyan dashed hairlines).
                f'<Shape ID="12" Name="GuideV" Type="Guide">'
                f'<Cell N="PinX" V="2.4" U="IN"/><Cell N="PinY" V="4.25" U="IN"/><Cell N="Angle" V="1.5707963267948966" U="RAD"/>'
                f'<Cell N="BeginX" V="2.4"/><Cell N="BeginY" V="0"/><Cell N="EndX" V="2.4"/><Cell N="EndY" V="8.5"/></Shape>'
                f'<Shape ID="13" Name="GuideH" Type="Guide">'
                f'<Cell N="PinX" V="5.5" U="IN"/><Cell N="PinY" V="4.4" U="IN"/><Cell N="Angle" V="0" U="RAD"/>'
                f'<Cell N="BeginX" V="0"/><Cell N="BeginY" V="4.4"/><Cell N="EndX" V="11"/><Cell N="EndY" V="4.4"/></Shape>'
                f"</Shapes></PageContents>",
            )
            z.writestr(
                "visio/pages/_rels/page1.xml.rels",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<Relationships xmlns="{ns_pr}">'
                f'<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>'
                f"</Relationships>",
            )
            z.writestr("visio/media/image1.png", make_badge_png_bytes())
            z.writestr(
                "visio/pages/page2.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<PageContents xmlns="{ns}"><Shapes>'
                f'<Shape ID="100" Name="BorderFrame" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="4.25"/><Cell N="Width" V="10.4"/><Cell N="Height" V="7.9"/>'
                f'<Cell N="LocPinX" V="5.2"/><Cell N="LocPinY" V="3.95"/>'
                f'<Cell N="FillPattern" V="0"/><Cell N="LineColor" V="#94A3B8"/><Cell N="LineWeight" V="0.014"/>'
                f"{rect_geom}</Shape>"
                # Live <fld> title block on [BG] TitleBlock (bottom-left so bottom-right Mini-map stays unobstructed; stale cached values prove live field evaluation!).
                f'<Shape ID="101" Name="TitleBadge" Type="Shape">'
                f'<Cell N="PinX" V="2.4"/><Cell N="PinY" V="0.65"/><Cell N="Width" V="3.4"/><Cell N="Height" V="0.55"/>'
                f'<Cell N="LocPinX" V="1.7"/><Cell N="LocPinY" V="0.275"/>'
                f'<Cell N="FillForegnd" V="#F8FAFC"/><Cell N="LineColor" V="#94A3B8"/><Cell N="LineWeight" V="0.014"/>'
                f'<Section N="Field">'
                f'<Row IX="0"><Cell N="Value" V="STALE" F="PAGENAME()" U="STR"/></Row>'
                f'<Row IX="1"><Cell N="Value" V="0" F="PAGENUMBER()"/></Row>'
                f'<Row IX="2"><Cell N="Value" V="0" F="NUMBEROFPAGES()"/></Row>'
                f"</Section>"
                f'{rect_geom}<Text><fld IX="0"/> — Page <fld IX="1"/>/<fld IX="2"/></Text></Shape>'
                f"</Shapes></PageContents>",
            )
        if include_vba:
            doc_rels.append(
                '<Relationship Id="rId99" Type="http://schemas.microsoft.com/office/2006/relationships/vbaProject" Target="vbaProject.bin"/>'
            )
            z.writestr("visio/vbaProject.bin", b"VM_GATE_INERT_VBA_PAYLOAD_0123456789")
        z.writestr(
            "visio/_rels/document.xml.rels",
            f'<?xml version="1.0" encoding="UTF-8"?>'
            f'<Relationships xmlns="{ns_pr}">{"".join(doc_rels)}</Relationships>',
        )
    return buf.getvalue()


def make_vdx_bytes():
    return (
        b'<?xml version="1.0" encoding="UTF-8"?>'
        b'<VisioDocument xmlns="http://schemas.microsoft.com/visio/2003/core">'
        b"<DocumentProperties><Title>VM Gate Legacy VDX</Title></DocumentProperties>"
        b"<VBProjectData>Vk1fR0FURV9WRFhfSU5FUlRfVkJB</VBProjectData>"
        b"<Pages>"
        b'<Page ID="0" Name="VDX-Page-1">'
        b"<PageSheet><PageProps><PageWidth>11</PageWidth><PageHeight>8.5</PageHeight></PageProps></PageSheet>"
        b"<Shapes>"
        b'<Shape ID="1" Name="LegacyBox" Type="Shape">'
        b"<XForm><PinX>3</PinX><PinY>5</PinY><Width>2</Width><Height>1</Height><LocPinX>1</LocPinX><LocPinY>0.5</LocPinY></XForm>"
        b"<Fill><FillForegnd>#2563EB</FillForegnd></Fill>"
        b'<Geom IX="0">'
        b'<MoveTo IX="1"><X>0</X><Y>0</Y></MoveTo>'
        b'<LineTo IX="2"><X>2</X><Y>0</Y></LineTo>'
        b'<LineTo IX="3"><X>2</X><Y>1</Y></LineTo>'
        b'<LineTo IX="4"><X>0</X><Y>1</Y></LineTo>'
        b'<LineTo IX="5"><X>0</X><Y>0</Y></LineTo>'
        b"</Geom>"
        b"<Text>Legacy VDX</Text>"
        b"</Shape>"
        b"</Shapes>"
        b"</Page>"
        b"</Pages>"
        b"</VisioDocument>\n"
    )


def vsd_compress_lzss(src):
    """Clean-room Visio 4096-byte ring-buffer LZSS encoder matching officina-convert/src/vsd/read.rs."""
    ring = bytearray(4096)
    ring_pos = 0x0FEE
    out = bytearray()
    n = len(src)
    i = 0
    while i < n:
        flag_idx = len(out)
        out.append(0)
        flags = 0
        for bit in range(8):
            if i >= n:
                break
            max_match = min(n - i, 18)
            best_len = 0
            best_addr = 0
            if max_match >= 3:
                lookback = min(i, 256)
                for dist in range(1, lookback + 1):
                    cand = (ring_pos - dist) & 0x0FFF
                    mlen = 0
                    a = cand
                    while mlen < max_match and mlen < dist:
                        if ring[a] != src[i + mlen]:
                            break
                        a = (a + 1) & 0x0FFF
                        mlen += 1
                    if mlen >= 3 and mlen > best_len:
                        best_len = mlen
                        best_addr = cand
                        if best_len == max_match:
                            break
            if best_len >= 3:
                out.append(best_addr & 0xFF)
                out.append(((best_addr >> 4) & 0xF0) | ((best_len - 3) & 0x0F))
                for _ in range(best_len):
                    b = src[i]
                    i += 1
                    ring[ring_pos] = b
                    ring_pos = (ring_pos + 1) & 0x0FFF
            else:
                flags |= 1 << bit
                b = src[i]
                i += 1
                out.append(b)
                ring[ring_pos] = b
                ring_pos = (ring_pos + 1) & 0x0FFF
        out[flag_idx] = flags
    return bytes(out)


def write_cfb_v3(top_streams, storage_name=None, storage_streams=None):
    """Builds a minimal valid OLE2 CFB v3 container with top-level streams and an optional storage."""
    SSZ = 512
    PER = SSZ // 4
    MINI_CUTOFF = 4096
    ENDOFCHAIN = 0xFFFFFFFE
    FREESECT = 0xFFFFFFFF
    FATSECT = 0xFFFFFFFD
    DIFSECT = 0xFFFFFFFC
    NOSTREAM = 0xFFFFFFFF

    # Collect all streams so mini/regular sector allocation is unified.
    # Directory layout:
    #   0: Root Entry (kind=5)
    #   1..=len(top_entries): top-level streams + optional storage
    #   remaining: child streams under optional storage
    dir_items = []
    for name, data in top_streams:
        dir_items.append({"name": name, "kind": 2, "data": data, "top": True, "child": NOSTREAM})
    storage_idx = None
    child_indices = []
    if storage_name is not None:
        storage_idx = len(dir_items) + 1
        dir_items.append({"name": storage_name, "kind": 1, "data": b"", "top": True, "child": NOSTREAM})
        for cname, cdata in (storage_streams or []):
            child_indices.append(len(dir_items) + 1)
            dir_items.append({"name": cname, "kind": 2, "data": cdata, "top": False, "child": NOSTREAM})

    mini = bytearray()
    minifat = []
    starts = [ENDOFCHAIN] * len(dir_items)
    for idx, item in enumerate(dir_items):
        d = item["data"]
        if item["kind"] == 2 and 0 < len(d) < MINI_CUTOFF:
            first = len(minifat)
            n = (len(d) + 63) // 64
            for k in range(n):
                minifat.append(ENDOFCHAIN if k + 1 == n else first + k + 1)
            mini.extend(d)
            mini.extend(b"\0" * (n * 64 - len(d)))
            starts[idx] = first

    sectors = []
    fat = []

    def put_sectors(blob):
        if not blob:
            return ENDOFCHAIN
        first = len(sectors)
        n = (len(blob) + SSZ - 1) // SSZ
        for k in range(n):
            chunk = blob[k * SSZ : (k + 1) * SSZ]
            sectors.append(chunk + b"\0" * (SSZ - len(chunk)))
            fat.append(ENDOFCHAIN if k + 1 == n else first + k + 1)
        return first

    for idx, item in enumerate(dir_items):
        d = item["data"]
        if item["kind"] == 2 and len(d) >= MINI_CUTOFF:
            starts[idx] = put_sectors(d)

    mini_start = put_sectors(bytes(mini))
    mf_bytes = b"".join(struct.pack("<I", v) for v in minifat)
    minifat_start = put_sectors(mf_bytes)

    def name_key(n):
        return (len(n.encode("utf-16-le")) // 2, n.upper())

    def build_bst(indices, links):
        if not indices:
            return NOSTREAM
        m = len(indices) // 2
        left = build_bst(indices[:m], links)
        right = build_bst(indices[m + 1 :], links)
        links[indices[m]] = (left, right)
        return indices[m]

    links = {i + 1: (NOSTREAM, NOSTREAM) for i in range(len(dir_items))}
    top_ids = sorted(
        [i + 1 for i, it in enumerate(dir_items) if it["top"]],
        key=lambda did: name_key(dir_items[did - 1]["name"]),
    )
    root_child = build_bst(top_ids, links)
    if storage_idx is not None and child_indices:
        c_sorted = sorted(child_indices, key=lambda did: name_key(dir_items[did - 1]["name"]))
        dir_items[storage_idx - 1]["child"] = build_bst(c_sorted, links)

    total_entries = ((len(dir_items) + 1 + 3) // 4) * 4
    dir_buf = bytearray(total_entries * 128)

    def set_dir_entry(at, name, kind, left, right, child, start, size):
        off = at * 128
        u16 = name.encode("utf-16-le")[:62]
        dir_buf[off : off + len(u16)] = u16
        struct.pack_into("<H", dir_buf, off + 0x40, len(u16) + 2 if kind != 0 else 0)
        dir_buf[off + 0x42] = kind
        dir_buf[off + 0x43] = 1 if kind != 0 else 0
        struct.pack_into("<III", dir_buf, off + 0x44, left, right, child)
        struct.pack_into("<IQ", dir_buf, off + 0x74, start, size)

    for k in range(len(dir_items) + 1, total_entries):
        set_dir_entry(k, "", 0, NOSTREAM, NOSTREAM, NOSTREAM, 0, 0)

    set_dir_entry(
        0,
        "Root Entry",
        5,
        NOSTREAM,
        NOSTREAM,
        root_child,
        ENDOFCHAIN if not mini else mini_start,
        len(mini),
    )
    for idx, item in enumerate(dir_items):
        did = idx + 1
        left, right = links[did]
        st = starts[idx] if (item["kind"] == 2 and item["data"]) else (0 if item["kind"] == 1 else ENDOFCHAIN)
        set_dir_entry(did, item["name"], item["kind"], left, right, item["child"], st, len(item["data"]))

    dir_start = put_sectors(bytes(dir_buf))

    nfat = 1
    while True:
        ndifat = max(0, (nfat - 109 + (PER - 2)) // (PER - 1)) if nfat > 109 else 0
        if nfat * PER >= len(sectors) + nfat + ndifat:
            break
        nfat += 1

    fat_first = len(sectors)
    fat.extend([FATSECT] * nfat)
    difat_first = fat_first + nfat
    fat.extend([DIFSECT] * ndifat)
    fat.extend([FREESECT] * (nfat * PER - len(fat)))
    for k in range(nfat):
        sectors.append(b"".join(struct.pack("<I", v) for v in fat[k * PER : (k + 1) * PER]))
    for d in range(ndifat):
        vals = [
            fat_first + (109 + d * (PER - 1) + i) if (109 + d * (PER - 1) + i) < nfat else FREESECT
            for i in range(PER - 1)
        ]
        vals.append(difat_first + d + 1 if d + 1 < ndifat else ENDOFCHAIN)
        sectors.append(b"".join(struct.pack("<I", v) for v in vals))

    hdr = bytearray(SSZ)
    hdr[0:8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"
    struct.pack_into("<HHHHH", hdr, 0x18, 0x3E, 3, 0xFFFE, 9, 6)
    struct.pack_into("<II", hdr, 0x2C, nfat, dir_start)
    struct.pack_into(
        "<IIIII",
        hdr,
        0x38,
        MINI_CUTOFF,
        ENDOFCHAIN if not minifat else minifat_start,
        (len(mf_bytes) + SSZ - 1) // SSZ,
        difat_first if ndifat > 0 else ENDOFCHAIN,
        ndifat,
    )
    for k in range(109):
        struct.pack_into("<I", hdr, 0x4C + 4 * k, fat_first + k if k < nfat else FREESECT)

    return bytes(hdr) + b"".join(sectors)


def make_vsd_bytes():
    """Synthesizes a valid OLE2 CFB Visio v11 binary .vsd with LZSS streams + inert VBA storage."""
    NO_ID = 0xFFFFFFFF
    PTR_FMT_COMPRESSED = 0x0002
    PTR_FMT_CHUNK_STREAM = 0x0040
    PTR_FMT_POINTER_LIST = 0x0050

    def enc_str_v11(s):
        b = s.encode("utf-16-le")
        return struct.pack("<H", len(b)) + b

    def make_chunk(ctype, cid, level, payload):
        return struct.pack("<IIIIHB", ctype, cid, 0, len(payload), level, 0) + payload

    def enc_ptr_v11(ptype, offset, length, fmt):
        return struct.pack("<IIIIH", ptype, 0, offset, length, fmt)

    # Colors stream (chunk 0x0016)
    colors_payload = struct.pack("<I", 3) + bytes([0, 0, 0, 0, 255, 255, 255, 0, 0x25, 0x63, 0xEB, 0])
    colors_stream = make_chunk(0x0016, 0, 1, colors_payload)

    # FontNames stream (chunk 0x001E)
    fonts_stream = make_chunk(0x001E, 1, 1, struct.pack("<HH", 1, 0) + enc_str_v11("IBM Plex Sans"))

    # Page stream (chunk 0x0015 PAGE + 0x008C PAGE_PROPS + 0x004A SHAPE + XFORM/FILL/GEOM/TEXT)
    page = bytearray()
    page.extend(make_chunk(0x0015, 1, 1, struct.pack("<BI", 0, NO_ID) + enc_str_v11("VSD-Page-1")))
    page.extend(make_chunk(0x008C, 0, 2, struct.pack("<dd", 11.0, 8.5)))
    sh_hdr = struct.pack("<6I", NO_ID, NO_ID, NO_ID, NO_ID, NO_ID, NO_ID) + enc_str_v11("LegacyBinaryBox")
    page.extend(make_chunk(0x004A, 1, 2, sh_hdr))
    page.extend(make_chunk(0x0092, 0, 3, struct.pack("<7dBB", 4.0, 5.0, 2.5, 1.2, 1.25, 0.6, 0.0, 0, 0)))
    page.extend(make_chunk(0x0086, 0, 3, bytes([0xFF, 0xDB, 0xEA, 0xFE, 0, 1, 0xFF, 0xFF, 0xFF, 0, 1])))
    page.extend(make_chunk(0x006A, 0, 3, bytes([0])))
    page.extend(make_chunk(0x00A5, 1, 4, struct.pack("<dd", 0.0, 0.0)))
    page.extend(make_chunk(0x00A6, 2, 4, struct.pack("<dd", 2.5, 0.0)))
    page.extend(make_chunk(0x00A6, 3, 4, struct.pack("<dd", 2.5, 1.2)))
    page.extend(make_chunk(0x00A6, 4, 4, struct.pack("<dd", 0.0, 1.2)))
    page.extend(make_chunk(0x00A6, 5, 4, struct.pack("<dd", 0.0, 0.0)))
    txt_u16 = "Legacy VSD v11".encode("utf-16-le")
    page.extend(make_chunk(0x0089, 0, 3, struct.pack("<II", len(txt_u16) // 2, 2) + txt_u16))

    # Assemble VisioDocument v11 stream with LZSS-compressed sub-streams and trailer pointer list.
    stream = bytearray(0x36)
    stream[0:20] = b"Visio (TM) Drawing\r\n"
    stream[0x1A] = 11

    ptrs = []
    for stype, raw in ((0x001C, colors_stream), (0x001E, fonts_stream), (0x0016, bytes(page))):
        comp = vsd_compress_lzss(raw)
        off = len(stream)
        stream.extend(comp)
        ptrs.append((stype, off, len(comp), PTR_FMT_CHUNK_STREAM | PTR_FMT_COMPRESSED))

    trailer_raw = bytearray(struct.pack("<III", 4, len(ptrs), 0))
    for stype, off, length, fmt in ptrs:
        trailer_raw.extend(enc_ptr_v11(stype, off, length, fmt))
    trailer_comp = vsd_compress_lzss(bytes(trailer_raw))
    trailer_off = len(stream)
    stream.extend(trailer_comp)

    t_ptr = enc_ptr_v11(0x0014, trailer_off, len(trailer_comp), PTR_FMT_POINTER_LIST | PTR_FMT_COMPRESSED)
    stream[0x24 : 0x24 + len(t_ptr)] = t_ptr
    struct.pack_into("<I", stream, 0x1C, len(stream))

    # Minimal SummaryInformation property set with title.
    fmtid = bytes([
        0xE0, 0x85, 0x9F, 0xF2, 0xF9, 0x4F, 0x68, 0x10,
        0xAB, 0x91, 0x08, 0x00, 0x2B, 0x27, 0xB3, 0xD9,
    ])
    title_b = b"VM Gate Binary VSD v11\x00"
    sec = struct.pack("<IIIIII", 24 + len(title_b), 1, 2, 16, 0x001E, len(title_b)) + title_b
    summary = bytearray(48)
    struct.pack_into("<HH", summary, 0, 0xFFFE, 0)
    struct.pack_into("<I", summary, 24, 1)
    summary[28:44] = fmtid
    struct.pack_into("<I", summary, 44, 48)
    summary.extend(sec)

    return write_cfb_v3(
        [("VisioDocument", bytes(stream)), ("\x05SummaryInformation", bytes(summary))],
        storage_name="VBA",
        storage_streams=[("_VBA_PROJECT", b"VM_GATE_VSD_INERT_VBA_PAYLOAD")],
    )


def make_odg_bytes():
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("mimetype", b"application/vnd.oasis.opendocument.graphics", compress_type=zipfile.ZIP_STORED)
        z.writestr(
            "META-INF/manifest.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'
            '<manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.graphics"/>'
            '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'
            '<manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/>'
            "</manifest:manifest>",
            compress_type=zipfile.ZIP_DEFLATED,
        )
        z.writestr(
            "styles.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
            'xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" '
            'xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">'
            '<office:automatic-styles><style:page-layout style:name="PM1">'
            '<style:page-layout-properties fo:page-width="27.94cm" fo:page-height="21.59cm"/>'
            "</style:page-layout></office:automatic-styles>"
            '<office:master-styles><style:master-page style:name="Default" style:page-layout-name="PM1"/></office:master-styles>'
            "</office:document-styles>",
            compress_type=zipfile.ZIP_DEFLATED,
        )
        z.writestr(
            "content.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
            'xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" '
            'xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" '
            'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">'
            '<office:body><office:drawing>'
            '<draw:page draw:name="ODG-Page-1" draw:master-page-name="Default">'
            '<draw:rect draw:id="r1" svg:x="2cm" svg:y="2cm" svg:width="5cm" svg:height="3cm"><text:p>ODG Box</text:p></draw:rect>'
            "</draw:page></office:drawing></office:body></office:document-content>",
            compress_type=zipfile.ZIP_DEFLATED,
        )
    return buf.getvalue()


def make_odg_hostile_link_bytes():
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr("mimetype", b"application/vnd.oasis.opendocument.graphics", compress_type=zipfile.ZIP_STORED)
        z.writestr(
            "META-INF/manifest.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'
            '<manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.graphics"/>'
            '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'
            "</manifest:manifest>",
            compress_type=zipfile.ZIP_DEFLATED,
        )
        z.writestr(
            "content.xml",
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
            'xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" '
            'xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0" '
            'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
            'xmlns:xlink="http://www.w3.org/1999/xlink">'
            '<office:body><office:drawing>'
            '<draw:page draw:name="Hostile-ODG">'
            '<draw:a xlink:href="javascript:alert(1)">'
            '<draw:rect draw:id="r1" svg:x="2cm" svg:y="2cm" svg:width="5cm" svg:height="3cm"><text:p>Safe Box</text:p></draw:rect>'
            "</draw:a>"
            "</draw:page></office:drawing></office:body></office:document-content>",
            compress_type=zipfile.ZIP_DEFLATED,
        )
    return buf.getvalue()


def make_drawio_bytes():
    """Synthesizes a valid compressed (base64 + raw-deflate + URL-encoded) multi-page .drawio mxfile."""
    def compress_model(model_xml):
        quoted = urllib.parse.quote(model_xml, safe="").encode("utf-8")
        comp = zlib.compressobj(level=9, method=zlib.DEFLATED, wbits=-15)
        raw = comp.compress(quoted) + comp.flush()
        return base64.b64encode(raw).decode("ascii")

    page1_xml = (
        '<mxGraphModel dx="1000" dy="600" grid="1" gridSize="10" page="1" pageScale="1" pageWidth="1056" pageHeight="816">'
        "<root>"
        '<mxCell id="0"/>'
        '<mxCell id="1" parent="0"/>'
        '<mxCell id="2" value="Atrium Ingress" style="rounded=1;whiteSpace=wrap;html=1;fillColor=#dbeafe;strokeColor=#2563eb;" vertex="1" parent="1">'
        '<mxGeometry x="96" y="144" width="168" height="72" as="geometry"/></mxCell>'
        '<mxCell id="3" value="Portcullis Policy" style="rhombus;whiteSpace=wrap;html=1;fillColor=#fef3c7;strokeColor=#d97706;" vertex="1" parent="1">'
        '<mxGeometry x="384" y="132" width="144" height="96" as="geometry"/></mxCell>'
        '<mxCell id="4" value="TLS" style="edgeStyle=orthogonalEdgeStyle;rounded=0;html=1;endArrow=block;endFill=1;strokeColor=#1e293b;" edge="1" parent="1" source="2" target="3">'
        '<mxGeometry relative="1" as="geometry"/></mxCell>'
        "</root></mxGraphModel>"
    )
    page2_xml = (
        '<mxGraphModel dx="1000" dy="600" grid="1" gridSize="10" page="1" pageScale="1" pageWidth="1056" pageHeight="816">'
        "<root>"
        '<mxCell id="0"/>'
        '<mxCell id="1" parent="0"/>'
        '<mxCell id="10" value="Tessera CAS" style="shape=cylinder3;whiteSpace=wrap;html=1;fillColor=#dcfce7;strokeColor=#16a34a;" vertex="1" parent="1">'
        '<mxGeometry x="192" y="144" width="120" height="120" as="geometry"/></mxCell>'
        "</root></mxGraphModel>"
    )
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<mxfile host="Atrium VM Gate" compressed="true">\n'
        f'  <diagram id="page-1" name="Topology">{compress_model(page1_xml)}</diagram>\n'
        f'  <diagram id="page-2" name="Storage">{compress_model(page2_xml)}</diagram>\n'
        "</mxfile>\n"
    ).encode("utf-8")


def make_svg_bytes():
    return (
        b'<?xml version="1.0" encoding="UTF-8"?>'
        b'<svg xmlns="http://www.w3.org/2000/svg" width="400" height="240" viewBox="0 0 400 240">'
        b'<rect x="20" y="20" width="140" height="80" fill="#2563eb" stroke="#1e3a8a" stroke-width="2"/>'
        b'<circle cx="280" cy="60" r="40" fill="#16a34a" stroke="#14532d" stroke-width="2"/>'
        b'<path d="M160 60 L240 60" fill="none" stroke="#111827" stroke-width="2"/>'
        b'<text x="40" y="65" font-size="14" fill="#ffffff">SVG Node</text>'
        b"</svg>\n"
    )


def make_mmd_bytes():
    return (
        b"flowchart TD\n"
        b"    subgraph Core[\"Atrium Core\"]\n"
        b"        A[Ingress] -->|TLS| B{Portcullis}\n"
        b"        B -->|Allow| C[(Tessera CAS)]\n"
        b"    end\n"
        b"    B -.->|Audit| D([Laminar])\n"
    )


def make_dot_bytes():
    return (
        b"digraph AtriumPipeline {\n"
        b"    rankdir=LR;\n"
        b"    subgraph cluster_edge {\n"
        b"        label=\"Edge Tier\";\n"
        b"        gw [label=\"Gateway\", shape=box, fillcolor=\"#dbeafe\"];\n"
        b"        auth [label=\"Vestibulum\", shape=diamond];\n"
        b"    }\n"
        b"    store [label=\"Tessera\", shape=cylinder];\n"
        b"    gw -> auth -> store [label=\"RPC\"];\n"
        b"}\n"
    )


def make_zipbomb_vsdx():
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        # 128 MiB of zeros compresses to ~128 KiB (> 100:1 zip ratio bomb).
        z.writestr("[Content_Types].xml", b"0" * (128 * 1024 * 1024))
    return buf.getvalue()


def make_dtd_vsdx():
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr(
            "[Content_Types].xml",
            '<?xml version="1.0"?><!DOCTYPE Types [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><Types/>',
        )
    return buf.getvalue()


def make_svg_use_bomb():
    defs = ['<g id="g0"><rect width="10" height="10"/></g>']
    for lvl in range(1, 12):
        uses = "".join(f'<use href="#g{lvl - 1}"/>' for _ in range(10))
        defs.append(f'<g id="g{lvl}">{uses}</g>')
    return (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">'
        f'<defs>{"".join(defs)}</defs><use href="#g11"/></svg>'
    ).encode()


def make_puml_bytes():
    return (
        "@startuml\n"
        "!include</etc/passwd>\n"
        "left to right direction\n"
        "package \"Platform\" as plat {\n"
        "  component \"API Gateway\" as gw\n"
        "  database \"Tessera Store\" as db\n"
        "}\n"
        "actor \"Client\" as usr\n"
        "usr --> gw : HTTPS\n"
        "gw ..> db : CAS\n"
        "@enduml\n"
    ).encode()


def make_d2_bytes():
    return (
        "direction: right\n"
        "...@/etc/passwd\n"
        "vpc: \"Atrium VPC\" {\n"
        "  gw: \"Ingress Gateway\"\n"
        "  db: \"Tessera Store\" {\n"
        "    shape: cylinder\n"
        "  }\n"
        "}\n"
        "user: \"Client\" {\n"
        "  shape: person\n"
        "}\n"
        "user -> vpc.gw: \"HTTPS\"\n"
        "vpc.gw -> vpc.db: \"CAS\"\n"
    ).encode()


def make_excalidraw_bytes():
    doc = {
        "type": "excalidraw",
        "version": 2,
        "source": "atrium-vm-gate",
        "elements": [
            {
                "id": "frame1",
                "type": "frame",
                "x": 40,
                "y": 40,
                "width": 520,
                "height": 220,
                "name": "Atrium Core",
                "strokeColor": "#475569",
                "backgroundColor": "transparent",
                "strokeWidth": 1,
                "strokeStyle": "solid",
                "opacity": 100,
                "angle": 0,
                "isDeleted": False,
            },
            {
                "id": "rect1",
                "type": "rectangle",
                "x": 80,
                "y": 100,
                "width": 160,
                "height": 80,
                "frameId": "frame1",
                "strokeColor": "#1d4ed8",
                "backgroundColor": "#dbeafe",
                "strokeWidth": 2,
                "strokeStyle": "solid",
                "opacity": 100,
                "angle": 0,
                "link": "javascript:alert(1)",
                "boundElements": [
                    {"id": "txt1", "type": "text"},
                    {"id": "arr1", "type": "arrow"},
                ],
                "isDeleted": False,
            },
            {
                "id": "txt1",
                "type": "text",
                "x": 95,
                "y": 128,
                "width": 130,
                "height": 24,
                "containerId": "rect1",
                "text": "Ingress Gateway",
                "fontSize": 16,
                "strokeColor": "#111827",
                "opacity": 100,
                "isDeleted": False,
            },
            {
                "id": "rect2",
                "type": "ellipse",
                "x": 360,
                "y": 100,
                "width": 160,
                "height": 80,
                "frameId": "frame1",
                "strokeColor": "#15803d",
                "backgroundColor": "#dcfce7",
                "strokeWidth": 2,
                "strokeStyle": "solid",
                "opacity": 100,
                "angle": 0,
                "boundElements": [
                    {"id": "txt2", "type": "text"},
                    {"id": "arr1", "type": "arrow"},
                ],
                "isDeleted": False,
            },
            {
                "id": "txt2",
                "type": "text",
                "x": 380,
                "y": 128,
                "width": 120,
                "height": 24,
                "containerId": "rect2",
                "text": "Tessera CAS",
                "fontSize": 16,
                "strokeColor": "#111827",
                "opacity": 100,
                "isDeleted": False,
            },
            {
                "id": "arr1",
                "type": "arrow",
                "x": 240,
                "y": 140,
                "width": 120,
                "height": 0,
                "points": [[0, 0], [120, 0]],
                "startBinding": {"elementId": "rect1", "focus": 0, "gap": 1},
                "endBinding": {"elementId": "rect2", "focus": 0, "gap": 1},
                "startArrowhead": None,
                "endArrowhead": "arrow",
                "strokeColor": "#334155",
                "strokeWidth": 2,
                "strokeStyle": "dashed",
                "opacity": 100,
                "isDeleted": False,
            },
        ],
        "appState": {"viewBackgroundColor": "#ffffff"},
        "files": {},
    }
    return json.dumps(doc).encode("utf-8")


class SerialReader:
    def __init__(self, proc, logf):
        self.proc = proc
        self.logf = logf
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                with self.cond:
                    self.eof = True
                    self.cond.notify_all()
                return
            self.logf.write(chunk)
            self.logf.flush()
            with self.cond:
                self.buf.extend(chunk)
                self.cond.notify_all()

    def wait_for(self, pattern, timeout_s, start_pos=0):
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return bytes(self.buf[start_pos:m.end()]), m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pattern!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timeout ({timeout_s}s) waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)


def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i : i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


test_exes = load_test_artifacts(TESTS_JSON)
scale_exes = load_test_artifacts(SCALE_JSON)
pdf_exes = load_test_artifacts(PDF_TESTS_JSON)
unit_bin = test_exes[("lib", "officina_diagram")]
d1_bin = test_exes[("test", "d1_tests")]
d2_bin = test_exes[("test", "d2_tests")]
layout_bin = test_exes[("test", "layout_tests")]
fields_code_bin = test_exes[("test", "fields_and_code_tests")]
pro_vector_bin = test_exes[("test", "pro_vector_tests")]
wave6_bin = test_exes[("test", "wave6_engine_tests")]
wave7_bin = test_exes[("test", "wave7_tests")]
wave8_bin = test_exes[("test", "wave8_tests")]
wave9_bin = test_exes[("test", "wave9_tests")]
wave10_bin = test_exes[("test", "wave10_tests")]
wave11_bin = test_exes[("test", "wave11_tests")]
wave13_bin = test_exes[("test", "wave13_tests")]
scale_bin = scale_exes[("test", "scale_bench")]
pdf_lib_bin = pdf_exes[("lib", "officina_pdf")]

try:
    with tempfile.TemporaryDirectory(prefix="diagram-gate-") as td:
        bin_map = [
            ("officina-convert", CONVERT_BIN),
            ("atrium-diagram", APP_BIN),
            ("frescod", FRESCOD_BIN),
            ("officina_diagram_unit", unit_bin),
            ("officina_diagram_d1", d1_bin),
            ("officina_diagram_d2", d2_bin),
            ("officina_diagram_layout", layout_bin),
            ("officina_diagram_fields_code", fields_code_bin),
            ("officina_diagram_pro_vector", pro_vector_bin),
            ("officina_diagram_wave6", wave6_bin),
            ("officina_diagram_wave7", wave7_bin),
            ("officina_diagram_wave8", wave8_bin),
            ("officina_diagram_wave9", wave9_bin),
            ("officina_diagram_wave10", wave10_bin),
            ("officina_diagram_wave11", wave11_bin),
            ("officina_diagram_wave13", wave13_bin),
            ("officina_diagram_scale_bench", scale_bin),
            ("officina_pdf_lib", pdf_lib_bin),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            fixtures = {
                "fixtures/sample.vsdx": make_vsdx_bytes("vsdx", False),
                "fixtures/sample-richtext.vsdx": make_vsdx_richtext_bytes(),
                "fixtures/sample.vssx": make_vsdx_bytes("vssx", False),
                "fixtures/sample.vsdm": make_vsdx_bytes("vsdm", True),
                "fixtures/sample.vdx": make_vdx_bytes(),
                "fixtures/sample.vsd": make_vsd_bytes(),
                "fixtures/sample.odg": make_odg_bytes(),
                "fixtures/sample-hostile-link.odg": make_odg_hostile_link_bytes(),
                "fixtures/sample.drawio": make_drawio_bytes(),
                "fixtures/sample.svg": make_svg_bytes(),
                "fixtures/sample.mmd": make_mmd_bytes(),
                "fixtures/sample.dot": make_dot_bytes(),
                "fixtures/sample.puml": make_puml_bytes(),
                "fixtures/sample.d2": make_d2_bytes(),
                "fixtures/sample.excalidraw": make_excalidraw_bytes(),
                "fixtures/evil-zipbomb.vsdx": make_zipbomb_vsdx(),
                "fixtures/evil-dtd.vsdx": make_dtd_vsdx(),
                "fixtures/evil-use-bomb.svg": make_svg_use_bomb(),
            }
            for arcname, data in fixtures.items():
                ti = tarfile.TarInfo(name=arcname)
                ti.size = len(data)
                ti.mode = 0o644
                tf.addfile(ti, io.BytesIO(data))

            # Include IBM Plex and Phosphor icon fonts if present in repo so headless frescod renders crisp text + icons.
            for font_sub in ("ibm-plex", "phosphor"):
                fonts_dir = os.path.join(ROOT, "fonts", font_sub)
                if os.path.isdir(fonts_dir):
                    for fn in sorted(os.listdir(fonts_dir)):
                        if fn.endswith(".ttf"):
                            tf.add(os.path.join(fonts_dir, fn), arcname=f"fonts/{fn}")

    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)
except Exception:
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
rows = []
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    vmm_cmd = [
        VAAHANA,
        "run",
        "--kernel",
        UEFI,
        "--mem",
        "2G",
        "--smp",
        "4",
        "--disk",
        RUN_RAW,
        "--disk",
        STAGE_TAR,
    ]

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        # Root-only guest workdir (AGENTS.md: root never writes a predictable path in /tmp).
        RUN_DIR = "/root/diagram-gate/run"
        send_cmd(
            proc,
            reader,
            f"rm -rf /root/diagram-gate; mkdir -m 0700 -p /root/diagram-gate {RUN_DIR} && mkdir -p /usr/local/share/fonts/ibm-plex",
            "MKD",
            30,
        )
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /root/diagram-gate; echo stage_rc=$?", "STAGED", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "if [ -d /root/diagram-gate/fonts ]; then cp /root/diagram-gate/fonts/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true; fi", "FONTS", 30)

        # 1-11: Capsicum-sandboxed officina-convert round-trips (including .vdx, binary .vsd, .drawio, Mermaid .mmd, Graphviz .dot, PlantUML .puml).
        conv_cases = [
            ("guest_convert_vsdx", "vsdx", "sample.vsdx", "out-vsdx.odiagram", "0400", "", "", False),
            ("guest_convert_vsdx_richtext", "vsdx", "sample-richtext.vsdx", "out-vsdx-richtext.odiagram", "0400", "Bold bullet", "", False),
            ("guest_convert_vssx", "vssx", "sample.vssx", "out-vssx.ostencil", "0500", "", "", False),
            ("guest_convert_vsdm", "vsdm", "sample.vsdm", "out-vsdm.odiagram", "0400", "VM_GATE_INERT_VBA_PAYLOAD_0123456789", "", True),
            ("guest_convert_vdx", "vdx", "sample.vdx", "out-vdx.odiagram", "0400", "", "", True),
            ("guest_convert_vsd", "vsd", "sample.vsd", "out-vsd.odiagram", "0400", "", "", True),
            ("guest_convert_odg", "odg", "sample.odg", "out-odg.odiagram", "0400", "", "", False),
            ("guest_convert_odg_hostile_link", "odg", "sample-hostile-link.odg", "out-odg-hostile.odiagram", "0400", "", "javascript:", True),
            ("guest_convert_drawio", "drawio", "sample.drawio", "out-drawio.odiagram", "0400", "", "", False),
            ("guest_convert_svg", "svg", "sample.svg", "out-svg.odiagram", "0400", "", "", False),
            ("guest_convert_mmd", "mmd", "sample.mmd", "out-mmd.odiagram", "0400", "", "", False),
            ("guest_convert_dot", "dot", "sample.dot", "out-dot.odiagram", "0400", "", "", False),
            ("guest_convert_puml", "puml", "sample.puml", "out-puml.odiagram", "0400", "", "/etc/passwd", True),
            ("guest_convert_d2", "d2", "sample.d2", "out-d2.odiagram", "0400", "", "/etc/passwd", True),
            ("guest_convert_excalidraw", "excalidraw", "sample.excalidraw", "out-excalidraw.odiagram", "0400", "", "javascript:", True),
        ]
        for idx, (label, kind, src, dst, kind_hex, extra_grep, forbid_grep, require_inert_note) in enumerate(conv_cases):
            cmd = (
                f"/root/diagram-gate/officina-convert {kind} "
                f"< /root/diagram-gate/fixtures/{src} > {RUN_DIR}/{dst} 2> {RUN_DIR}/{label}.err; "
                f"rc=$?; "
                f"hdr=$(dd if={RUN_DIR}/{dst} bs=1 count=12 2>/dev/null | od -An -tx1 | tr -d ' \\n'); "
                f"done_ok=$(grep -c '^done$' {RUN_DIR}/{label}.err 2>/dev/null || true); "
                f"extra_ok=1; "
            )
            if extra_grep:
                cmd += f"grep -qa '{extra_grep}' {RUN_DIR}/{dst} 2>/dev/null || extra_ok=0; "
            if forbid_grep:
                cmd += f"if grep -qa '{forbid_grep}' {RUN_DIR}/{dst} {RUN_DIR}/{label}.err 2>/dev/null; then extra_ok=0; fi; "
            if require_inert_note:
                # Inspect raw `.err` tab-delimited `note\tinert` line inside the guest before serial TTY OXTABS.
                cmd += f"awk -F'\\t' '$1==\"note\" && tolower($2)==\"inert\" {{c++}} END {{exit !(c>=1)}}' {RUN_DIR}/{label}.err 2>/dev/null || extra_ok=0; "
            cmd += f"echo CONV_RC=$rc HDR=$hdr DONE=$done_ok EXTRA=$extra_ok; cat {RUN_DIR}/{label}.err"
            out = send_cmd(proc, reader, cmd, f"C{idx}", 120)
            with open(os.path.join(EVIDENCE_DIR, f"{label}.log"), "w") as lf:
                lf.write(out)
            m = re.search(r"CONV_RC=(\d+) HDR=([0-9a-f]*) DONE=(\d+) EXTRA=(\d+)", out)
            if m and m.group(1) == "0" and m.group(2).startswith("4f46464943494e410000" + kind_hex) and m.group(3) == "1" and m.group(4) == "1":
                note_suffix = " + note\\tinert" if require_inert_note else ""
                rows.append((label, 0, f"Capsicum OK hdr={m.group(2)}{note_suffix}"))
            else:
                rows.append((label, 1, f"bad output: {m.group(0) if m else out[-160:]}"))

        # 6-8: Adversarial hostile inputs (must fail cleanly or cap with explicit Report note, zero crash/SIGKILL).
        adv_cases = [
            ("guest_adversarial_zipbomb", "vsdx", "evil-zipbomb.vsdx", True),
            ("guest_adversarial_dtd", "vsdx", "evil-dtd.vsdx", True),
            ("guest_adversarial_svg_use_bomb", "svg", "evil-use-bomb.svg", False),
        ]
        for idx, (label, kind, src, must_fail) in enumerate(adv_cases):
            # Inspect raw `.err` tab-delimited fields inside the guest before serial TTY OXTABS expands `\t`.
            cmd = (
                f"/root/diagram-gate/officina-convert {kind} "
                f"< /root/diagram-gate/fixtures/{src} > {RUN_DIR}/{label}.out 2> {RUN_DIR}/{label}.err; "
                f"rc=$?; "
                f"err_ok=$(awk -F'\\t' '$1==\"error\" && NF>=2 {{c++}} END {{print c+0}}' {RUN_DIR}/{label}.err 2>/dev/null || echo 0); "
                f"note_ok=$(awk -F'\\t' '$1==\"note\" && NF>=2 {{c++}} END {{print c+0}}' {RUN_DIR}/{label}.err 2>/dev/null || echo 0); "
                f"done_ok=$(grep -c '^done$' {RUN_DIR}/{label}.err 2>/dev/null || true); "
                f"echo ADV_RC=$rc ERR_LINE=$err_ok NOTE_LINE=$note_ok DONE_LINE=$done_ok; head -n 5 {RUN_DIR}/{label}.err"
            )
            out = send_cmd(proc, reader, cmd, f"A{idx}", 60)
            with open(os.path.join(EVIDENCE_DIR, f"{label}.log"), "w") as lf:
                lf.write(out)
            m = re.search(r"ADV_RC=(\d+) ERR_LINE=(\d+) NOTE_LINE=(\d+) DONE_LINE=(\d+)", out)
            rc = int(m.group(1)) if m else -1
            err_lines = int(m.group(2)) if m else 0
            note_lines = int(m.group(3)) if m else 0
            done_lines = int(m.group(4)) if m else 0
            if must_fail:
                ok_adv = rc == 1 and err_lines >= 1
                rows.append((label, 0 if ok_adv else 1, f"rc={rc} err_lines={err_lines} refused cleanly"))
            else:
                ok_adv = (rc == 1 and err_lines >= 1) or (rc == 0 and note_lines >= 1 and done_lines >= 1)
                rows.append((label, 0 if ok_adv else 1, f"rc={rc} err_lines={err_lines} note_lines={note_lines} bounded without silent drop"))

        # 14-22: Cross-compiled FreeBSD arm64 officina-diagram test binaries (incl. layout, fields_and_code, pro_vector, wave6_engine, wave7_tests, release scale_bench).
        expected_wave7_tests = {
            "comments_crud_undo_redo_journal_and_native_roundtrip",
            "comments_native_backwards_compat_without_chunk_8",
            "comments_pin_rendering_and_for_print_omission",
            "comments_hostile_bounds_rejected",
            "swimlane_pool_add_lane_and_undo_redo",
            "org_subordinate_builder_layout_glue_and_single_undo_redo",
            "all_six_builtin_templates_instantiate_roundtrip_and_render_svg",
            "templates_domain_specific_features_verified",
        }
        expected_wave8_tests = {
            "validation_flowchart_rules_cover_unconnected_orphan_decision_and_self_loop",
            "validation_integrity_review_and_atomic_out_of_bounds_autofix",
            "validation_scales_fast_on_2000_shapes_and_caps_at_max_issues",
            "hyperlink_resolver_and_undoable_ops_round_trip",
            "plantuml_export_emits_packages_typed_nodes_arrows_and_sanitizes_hostile_labels",
        }
        expected_wave9_tests = {
            "guides_crud_undo_redo_and_journal_replay",
            "guides_chunk9_roundtrip_backwards_compat_and_hostile_rejection",
            "guides_render_cyan_dashed_on_screen_and_omitted_for_print_and_svg",
            "smart_guides_snap_edges_centers_page_guides_and_skip_non_candidates",
            "smart_guides_detect_horizontal_and_vertical_equal_spacing_and_respect_cap",
            "custom_master_creation_style_propagation_undo_redo_and_stencil_extraction",
            "custom_master_rejects_invalid_and_oversized_inputs",
            "d2_export_containers_shapes_styles_arrows_and_hostile_escaping",
        }
        expected_wave10_tests = {
            "diff_identical_and_sub_epsilon_jitter_produces_empty_diff",
            "diff_detects_all_shape_change_kinds_and_highlights_removed_ghosts",
            "diff_cross_id_name_matched_pages_and_guides_comments",
            "diff_enforces_max_entries_and_max_markdown_bytes_and_non_finite_safety",
            "legend_card_categorizes_styled_layered_datagraphic_undo_redo_draw_svg_roundtrip",
            "legend_enforces_max_items_and_rejects_invalid_inputs",
            "bom_table_aggregates_components_totals_cost_undo_redo_svg_and_roundtrip",
            "bom_enforces_max_rows_and_rejects_invalid_inputs",
            "verifier_w10_regressions_dg_fallthrough_double_sign_and_saturating_md_totals",
        }
        expected_wave11_tests = {
            "mind_map_create_grow_sibling_undo_redo_and_roundtrip",
            "mind_map_cycle_and_bound_guards",
            "timeline_create_append_redistribute_undo_redo_and_roundtrip",
            "timeline_bounds_and_hostile_inputs",
            "all_eight_builtin_templates_instantiate_roundtrip_and_render_svg",
            "interactive_svg_semantics_escaping_hyperlinks_and_print_filtering",
            "export_png_at_dpi_scales_clamps_and_caps_at_4096",
            "verifier_w11_regressions_nan_mindmap_depth_cap_and_extreme_timeline_bar",
        }
        expected_wave13_tests = {
            "inline_rich_text_roundtrip_bold_italic_mono_and_bullets",
            "inline_rich_text_handles_unbalanced_markers_control_chars_utf8_and_bounds",
            "rich_text_style_patch_clamps_guards_toggles_bullets_undo_redo_and_renders",
            "set_shape_rich_text_preserves_base_style_and_roundtrips_odiagram",
            "table_create_edit_grow_lookup_undo_redo_roundtrip_and_render",
            "table_enforces_hard_bounds_tiny_pages_and_hostile_metadata",
        }
        test_suites = [
            ("guest_officina_diagram_unit", "officina_diagram_unit", ""),
            ("guest_officina_diagram_d1", "officina_diagram_d1", ""),
            ("guest_officina_diagram_d2", "officina_diagram_d2", ""),
            ("guest_officina_diagram_layout", "officina_diagram_layout", ""),
            ("guest_officina_diagram_fields_code", "officina_diagram_fields_code", ""),
            ("guest_officina_diagram_pro_vector", "officina_diagram_pro_vector", ""),
            ("guest_officina_diagram_wave6", "officina_diagram_wave6", ""),
            ("guest_officina_diagram_wave7", "officina_diagram_wave7", ""),
            ("guest_officina_diagram_wave8", "officina_diagram_wave8", ""),
            ("guest_officina_diagram_wave9", "officina_diagram_wave9", ""),
            ("guest_officina_diagram_wave10", "officina_diagram_wave10", ""),
            ("guest_officina_diagram_wave11", "officina_diagram_wave11", ""),
            ("guest_officina_diagram_wave13", "officina_diagram_wave13", ""),
            ("guest_officina_diagram_scale_bench", "officina_diagram_scale_bench", "--nocapture"),
            ("guest_officina_pdf_diagram", "officina_pdf_lib", "diagram"),
        ]
        for idx, (label, bin_name, extra_args) in enumerate(test_suites):
            out = send_cmd(
                proc,
                reader,
                f"cd /root/diagram-gate && /root/diagram-gate/{bin_name} {extra_args}; echo EXIT_CODE=$?",
                f"T{idx}",
                300,
            )
            with open(os.path.join(EVIDENCE_DIR, f"{label}.log"), "w") as lf:
                lf.write(out)
            m_rc = re.search(r"EXIT_CODE=(\d+)", out)
            rc = int(m_rc.group(1)) if m_rc else -1
            m_res = re.findall(r"test result: [^\r\n]+", out)
            summary = m_res[-1] if m_res else "no test result"
            if label == "guest_officina_diagram_wave7" and rc == 0:
                printed_ok = set(re.findall(r"test ([a-zA-Z0-9_:]+) \.\.\. ok", out))
                missing = sorted(expected_wave7_tests - printed_ok)
                if missing:
                    rc = 1
                    summary = f"missing reconciled tests: {', '.join(missing)}"
                else:
                    summary = f"{summary} ({len(expected_wave7_tests)}/{len(expected_wave7_tests)} reconciled)"
            if label == "guest_officina_diagram_wave8" and rc == 0:
                printed_ok = set(re.findall(r"test ([a-zA-Z0-9_:]+) \.\.\. ok", out))
                missing = sorted(expected_wave8_tests - printed_ok)
                if missing:
                    rc = 1
                    summary = f"missing reconciled tests: {', '.join(missing)}"
                else:
                    summary = f"{summary} ({len(expected_wave8_tests)}/{len(expected_wave8_tests)} reconciled)"
            if label == "guest_officina_diagram_wave9" and rc == 0:
                printed_ok = set(re.findall(r"test ([a-zA-Z0-9_:]+) \.\.\. ok", out))
                missing = sorted(expected_wave9_tests - printed_ok)
                if missing:
                    rc = 1
                    summary = f"missing reconciled tests: {', '.join(missing)}"
                else:
                    summary = f"{summary} ({len(expected_wave9_tests)}/{len(expected_wave9_tests)} reconciled)"
            if label == "guest_officina_diagram_wave10" and rc == 0:
                printed_ok = set(re.findall(r"test ([a-zA-Z0-9_:]+) \.\.\. ok", out))
                missing = sorted(expected_wave10_tests - printed_ok)
                if missing:
                    rc = 1
                    summary = f"missing reconciled tests: {', '.join(missing)}"
                else:
                    summary = f"{summary} ({len(expected_wave10_tests)}/{len(expected_wave10_tests)} reconciled)"
            if label == "guest_officina_diagram_wave11" and rc == 0:
                printed_ok = set(re.findall(r"test ([a-zA-Z0-9_:]+) \.\.\. ok", out))
                missing = sorted(expected_wave11_tests - printed_ok)
                if missing:
                    rc = 1
                    summary = f"missing reconciled tests: {', '.join(missing)}"
                else:
                    summary = f"{summary} ({len(expected_wave11_tests)}/{len(expected_wave11_tests)} reconciled)"
            if label == "guest_officina_diagram_wave13" and rc == 0:
                printed_ok = set(re.findall(r"test ([a-zA-Z0-9_:]+) \.\.\. ok", out))
                missing = sorted(expected_wave13_tests - printed_ok)
                if missing:
                    rc = 1
                    summary = f"missing reconciled tests: {', '.join(missing)}"
                else:
                    summary = f"{summary} ({len(expected_wave13_tests)}/{len(expected_wave13_tests)} reconciled)"
            if label == "guest_officina_pdf_diagram" and rc == 0:
                printed_ok = set(re.findall(r"test (diagram::[a-zA-Z0-9_:]+) \.\.\. ok", out))
                if len(printed_ok) < 15:
                    rc = 1
                    summary = f"expected >=15 diagram PDF tests, got {len(printed_ok)}"
                else:
                    summary = f"{summary} ({len(printed_ok)} diagram PDF tests verified)"
            rows.append((label, rc, summary))

        # 12: Headless frescod + atrium-diagram live smoke render on out-vsdx.odiagram.
        # Clear any pre-app blank screen*.png right before launching atrium-diagram so we only
        # accept a fresh frame painted after the app connects.
        smoke_cmd = (
            f"cd {RUN_DIR} && "
            f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG={RUN_DIR}/screen "
            f"FRESCOD_SOCK={RUN_DIR}/fresco.sock FRESCOD_WM_SOCK={RUN_DIR}/wm.sock "
            f"FRESCOD_INPUT_SOCK={RUN_DIR}/inject.sock "
            f"daemon -f -o {RUN_DIR}/frescod.log /root/diagram-gate/frescod </dev/null; "
            f"i=0; while [ $i -lt 45 ] && [ ! -S {RUN_DIR}/fresco.sock ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {RUN_DIR}/fresco.sock ]; then echo SMOKE=NO_FRESCOD; cat {RUN_DIR}/frescod.log; else "
            f"rm -f {RUN_DIR}/screen*.png; "
            f"env HOME={RUN_DIR} FRESCO_SOCKET={RUN_DIR}/fresco.sock "
            f"OFFICINA_CONVERT=/root/diagram-gate/officina-convert "
            f"daemon -f -o {RUN_DIR}/app.log /root/diagram-gate/atrium-diagram {RUN_DIR}/out-vsdx.odiagram </dev/null; "
            "i=0; shot=''; "
            "while [ $i -lt 30 ]; do "
            f"  shot=$(ls -t {RUN_DIR}/screen*.png 2>/dev/null | head -1); "
            "  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 3; break; fi; "
            "  sleep 1; i=$((i+1)); "
            "done; "
            "alive=0; pgrep -x atrium-diagram >/dev/null 2>&1 && alive=1; "
            f"panicked=0; grep -qi 'panicked' {RUN_DIR}/app.log 2>/dev/null && panicked=1; "
            f"shot=$(ls -t {RUN_DIR}/screen*.png 2>/dev/null | head -1); "
            "echo SMOKE=DONE ALIVE=$alive PANICKED=$panicked SHOT=$shot; "
            "if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
            "  echo __PNG_BEGIN__; b64encode \"$shot\" dummy | sed '1d;$d'; echo __PNG_END__; "
            "fi; "
            "pkill -x atrium-diagram 2>/dev/null || true; sleep 1; "
            "pkill -x frescod 2>/dev/null || true; "
            f"echo __APP_LOG__; cat {RUN_DIR}/app.log 2>/dev/null || true; "
            "fi"
        )
        smoke_out = send_cmd(proc, reader, smoke_cmd, "SMOKE", 180)
        with open(os.path.join(EVIDENCE_DIR, "guest_frescod_smoke.log"), "w") as lf:
            lf.write(smoke_out)

        m_sm = re.search(r"SMOKE=DONE ALIVE=(\d+) PANICKED=(\d+) SHOT=(\S*)", smoke_out)
        smoke_ok = bool(m_sm and m_sm.group(1) == "1" and m_sm.group(2) == "0" and m_sm.group(3))
        rows.append((
            "guest_frescod_atrium_diagram_smoke",
            0 if smoke_ok else 1,
            m_sm.group(0) if m_sm else "frescod/app smoke failed",
        ))

        def check_png_non_blank(png_bytes):
            if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
                return False, f"invalid PNG header ({len(png_bytes)} B)"
            pw, ph = struct.unpack(">II", png_bytes[16:24])
            bit_depth, color_type = png_bytes[24], png_bytes[25]
            if pw < 640 or ph < 400 or bit_depth != 8:
                return False, f"unexpected PNG {pw}x{ph} bpp={bit_depth}"
            idat = bytearray()
            pos = 8
            while pos + 12 <= len(png_bytes):
                clen = struct.unpack(">I", png_bytes[pos : pos + 4])[0]
                ctype = png_bytes[pos + 4 : pos + 8]
                cdata = png_bytes[pos + 8 : pos + 8 + clen]
                if ctype == b"IDAT":
                    idat.extend(cdata)
                elif ctype == b"IEND":
                    break
                pos += 12 + clen
            raw = zlib.decompress(bytes(idat))
            bpp = {2: 3, 6: 4, 0: 1, 4: 2}.get(color_type, 4)
            stride = 1 + pw * bpp
            if len(raw) < stride * ph:
                return False, f"truncated IDAT ({len(raw)} < {stride * ph})"
            # Sample non-empty scanlines and require multiple distinct pixel/byte values (non-blank UI render).
            distinct_samples = set()
            step_y = max(1, ph // 64)
            step_x = max(1, pw // 64)
            for y in range(0, ph, step_y):
                row_off = y * stride + 1
                for x in range(0, pw, step_x):
                    p = row_off + x * bpp
                    distinct_samples.add(raw[p : p + bpp])
                    if len(distinct_samples) >= 16:
                        return True, f"{pw}x{ph} non-blank (>={len(distinct_samples)} colors, {len(png_bytes)} B) -> {SHOT_PNG}"
            return False, f"blank/uniform PNG {pw}x{ph} (only {len(distinct_samples)} distinct samples; need >= 16)"

        png_ok = False
        png_note = "no PNG captured"
        m_png = re.search(r"__PNG_BEGIN__\r?\n(.*?)\r?\n__PNG_END__", smoke_out, re.S)
        if m_png:
            try:
                raw_b64 = re.sub(r"\s+", "", m_png.group(1))
                png_bytes = base64.b64decode(raw_b64)
                with open(SHOT_PNG, "wb") as pf:
                    pf.write(png_bytes)
                png_ok, png_note = check_png_non_blank(png_bytes)
            except Exception as exc:
                png_note = f"PNG verification failed: {exc}"
        rows.append(("host_screenshot_png_verified", 0 if png_ok else 1, png_note))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    if os.path.exists(RUN_RAW):
        subprocess.run(
            ["python3", os.path.join(ROOT, "scripts", "disposable-vm-cleanup.py"), VM_DIR, RUN_RAW_NAME],
            check=False,
        )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (not os.path.exists(RUN_RAW) and not os.path.exists(STAGE_TAR)) else 1
with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
    rf.write(f"__poweroff__\t{poweroff_rc}\tPSCI SYSTEM_OFF clean poweroff\n")
    rf.write(f"__cleanup__\t{cleanup_ok}\tdisposable clone & stage tar deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
