#!/bin/sh
# diagram-vm-check.sh: end-to-end FreeBSD 16 arm64 HVF Vaahana VM gate for
# Officina Diagram (docs/spec/officina-diagram.md §9, AGENTS.md).
#
# Runs host cross-build + parser-in-core symbol audit, stages stripped FreeBSD
# binaries and fixtures onto a fresh APFS `cp -c` disposable clone via a
# read-only VirtIO stage tar (never execve off a host share), verifies:
#   1. Capsicum-sandboxed `officina-convert` on .vsdx, .vssx, .vsdm (inert VBA
#      preserved), .vdx (inert <VBProjectData> reported), .odg, and .svg;
#   2. Adversarial hostile inputs rejected cleanly (zip bomb, XML DTD, SVG
#      <use> billion-laughs);
#   3. Cross-compiled `officina-diagram` unit/D1/D2 + release `scale_bench`
#      test binaries natively on FreeBSD 16 arm64;
#   4. Headless `frescod` + `atrium-diagram` live smoke render of a rich Wave 2
#      2-page architecture diagram (bottom Page Tabs, Swimlane container, linear
#      gradients, orthogonal & curved connectors with arrowheads & line jump,
#      Shape Data) + PNG evidence (>= 16 distinct colors);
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
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/diagram-vm-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
if [ ! -x "$LLVM_NM" ]; then
    LLVM_NM="$(command -v nm || true)"
fi

# 19 checks:
#   1 prereqs + 1 parser-in-core symbol check
#   + 6 Capsicum converter round-trips (vsdx, vssx, vsdm, vdx, odg, svg)
#   + 3 adversarial converter checks (zipbomb, dtd, svg-use-bomb)
#   + 4 FreeBSD guest officina-diagram test suites (unit, d1_tests, d2_tests, release scale_bench)
#   + 2 headless frescod + atrium-diagram smoke render & host PNG verification (>= 16 colors)
#   + 1 PSCI SYSTEM_OFF poweroff + 1 disposable clone cleanup
gate_begin diagram-vm-check 19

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
    (cd "$ROOT/officina-diagram" && cargo test --offline --no-run --features png --target "$RUST_TARGET" --lib --test d1_tests --test d2_tests --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-diagram-tests.json") \
        || gate_abort "cross-build officina-diagram tests ($RUST_TARGET)"
    (cd "$ROOT/officina-diagram" && cargo test --offline --release --no-run --features png --target "$RUST_TARGET" --test scale_bench --message-format=json-render-diagnostics > "$EVIDENCE_DIR/officina-diagram-scale-bench.json") \
        || gate_abort "cross-build officina-diagram release scale_bench ($RUST_TARGET)"
fi

CONVERT_BIN="$ROOT/officina-convert/target/$RUST_TARGET/release/officina-convert"
APP_BIN="$ROOT/atrium-diagram/target/$RUST_TARGET/release/atrium-diagram"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
TESTS_JSON="$EVIDENCE_DIR/officina-diagram-tests.json"
SCALE_JSON="$EVIDENCE_DIR/officina-diagram-scale-bench.json"

[ -f "$CONVERT_BIN" ] || gate_abort "missing $CONVERT_BIN"
[ -f "$APP_BIN" ] || gate_abort "missing $APP_BIN"
[ -f "$FRESCOD_BIN" ] || gate_abort "missing $FRESCOD_BIN"
[ -f "$TESTS_JSON" ] || gate_abort "missing $TESTS_JSON (run without --skip-build)"
[ -f "$SCALE_JSON" ] || gate_abort "missing $SCALE_JSON (run without --skip-build)"

# Host check 2: parser-in-core symbol & string audit on release `atrium-diagram`,
# positive-controlled on release `officina-convert` (AGENTS.md: positive-control every probe).
FORBIDDEN_RE='quick_xml::|roxmltree::|usvg::|navigator_svg::|navigator_image::'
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

RESULTS_FILE="$EVIDENCE_DIR/diagram-gate-results.tsv"
rm -f "$RESULTS_FILE"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$CONVERT_BIN" "$APP_BIN" "$FRESCOD_BIN" "$TESTS_JSON" "$SCALE_JSON" "$RESULTS_FILE" <<'PY'
import base64
import fcntl
import io
import json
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
    RESULTS_FILE,
) = sys.argv[1:14]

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
                '<Override PartName="/visio/pages/pages.xml" ContentType="application/vnd.ms-visio.pages+xml"/>'
                '<Override PartName="/visio/pages/page1.xml" ContentType="application/vnd.ms-visio.page+xml"/>'
                '<Override PartName="/visio/pages/page2.xml" ContentType="application/vnd.ms-visio.page+xml"/>'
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
                f'<PageContents xmlns="{ns}"><Shapes>'
                # Swimlane / Container box enclosing the architecture flow.
                f'<Shape ID="1" Name="PlatformSwimlane" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="4.4"/><Cell N="Width" V="9.4"/><Cell N="Height" V="6.2"/>'
                f'<Cell N="LocPinX" V="4.7"/><Cell N="LocPinY" V="3.1"/>'
                f'<Cell N="FillForegnd" V="#F1F5F9"/><Cell N="LineColor" V="#64748B"/><Cell N="LineWeight" V="0.018"/>'
                f'<Section N="User"><Row N="msvStructureType"><Cell N="Value" V="Container" U="STR"/></Row></Section>'
                f'<Section N="Property"><Row N="Domain"><Cell N="Label" V="Domain" U="STR"/><Cell N="Value" V="Atrium Core" U="STR"/></Row></Section>'
                f"{rect_geom}</Shape>"
                # Linear-gradient Ingress box with Shape Data properties.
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
                f'<Section N="Property">'
                f'<Row N="Tier"><Cell N="Label" V="Tier" U="STR"/><Cell N="Value" V="Edge" U="STR"/></Row>'
                f'<Row N="Owner"><Cell N="Label" V="Owner" U="STR"/><Cell N="Value" V="Network" U="STR"/></Row>'
                f"</Section>"
                f"{rect_geom}<Text>Atrium Ingress</Text></Shape>"
                # Linear-gradient Tessera Store box.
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
                f'<Section N="Property"><Row N="Tier"><Cell N="Label" V="Tier" U="STR"/><Cell N="Value" V="CAS" U="STR"/></Row></Section>'
                f"{rect_geom}<Text>Tessera Store</Text></Shape>"
                # Solid Emerald Laminar Core box.
                f'<Shape ID="4" Name="LaminarCore" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="6.4"/><Cell N="Width" V="2.2"/><Cell N="Height" V="1.0"/>'
                f'<Cell N="LocPinX" V="1.1"/><Cell N="LocPinY" V="0.5"/>'
                f'<Cell N="FillForegnd" V="#16A34A"/><Cell N="LineColor" V="#14532D"/><Cell N="LineWeight" V="0.02"/>'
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
                f"</Shapes></PageContents>",
            )
            z.writestr(
                "visio/pages/page2.xml",
                f'<?xml version="1.0" encoding="UTF-8"?>'
                f'<PageContents xmlns="{ns}"><Shapes>'
                f'<Shape ID="100" Name="BorderFrame" Type="Shape">'
                f'<Cell N="PinX" V="5.5"/><Cell N="PinY" V="4.25"/><Cell N="Width" V="10.4"/><Cell N="Height" V="7.9"/>'
                f'<Cell N="LocPinX" V="5.2"/><Cell N="LocPinY" V="3.95"/>'
                f'<Cell N="FillPattern" V="0"/><Cell N="LineColor" V="#94A3B8"/><Cell N="LineWeight" V="0.014"/>'
                f"{rect_geom}</Shape>"
                f'<Shape ID="101" Name="TitleBadge" Type="Shape">'
                f'<Cell N="PinX" V="9.1"/><Cell N="PinY" V="0.65"/><Cell N="Width" V="3.0"/><Cell N="Height" V="0.55"/>'
                f'<Cell N="LocPinX" V="1.5"/><Cell N="LocPinY" V="0.275"/>'
                f'<Cell N="FillForegnd" V="#F8FAFC"/><Cell N="LineColor" V="#94A3B8"/><Cell N="LineWeight" V="0.014"/>'
                f"{rect_geom}<Text>Atrium Wave 2</Text></Shape>"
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
unit_bin = test_exes[("lib", "officina_diagram")]
d1_bin = test_exes[("test", "d1_tests")]
d2_bin = test_exes[("test", "d2_tests")]
scale_bin = scale_exes[("test", "scale_bench")]

try:
    with tempfile.TemporaryDirectory(prefix="diagram-gate-") as td:
        bin_map = [
            ("officina-convert", CONVERT_BIN),
            ("atrium-diagram", APP_BIN),
            ("frescod", FRESCOD_BIN),
            ("officina_diagram_unit", unit_bin),
            ("officina_diagram_d1", d1_bin),
            ("officina_diagram_d2", d2_bin),
            ("officina_diagram_scale_bench", scale_bin),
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
                "fixtures/sample.vssx": make_vsdx_bytes("vssx", False),
                "fixtures/sample.vsdm": make_vsdx_bytes("vsdm", True),
                "fixtures/sample.vdx": make_vdx_bytes(),
                "fixtures/sample.odg": make_odg_bytes(),
                "fixtures/sample.svg": make_svg_bytes(),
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

        # 1-6: Capsicum-sandboxed officina-convert round-trips (including .vdx with inert <VBProjectData>).
        conv_cases = [
            ("guest_convert_vsdx", "vsdx", "sample.vsdx", "out-vsdx.odiagram", "0400", "", False),
            ("guest_convert_vssx", "vssx", "sample.vssx", "out-vssx.ostencil", "0500", "", False),
            ("guest_convert_vsdm", "vsdm", "sample.vsdm", "out-vsdm.odiagram", "0400", "VM_GATE_INERT_VBA_PAYLOAD_0123456789", True),
            ("guest_convert_vdx", "vdx", "sample.vdx", "out-vdx.odiagram", "0400", "", True),
            ("guest_convert_odg", "odg", "sample.odg", "out-odg.odiagram", "0400", "", False),
            ("guest_convert_svg", "svg", "sample.svg", "out-svg.odiagram", "0400", "", False),
        ]
        for idx, (label, kind, src, dst, kind_hex, extra_grep, require_inert_note) in enumerate(conv_cases):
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

        # 10-13: Cross-compiled FreeBSD arm64 officina-diagram test binaries (including release scale_bench).
        test_suites = [
            ("guest_officina_diagram_unit", "officina_diagram_unit", ""),
            ("guest_officina_diagram_d1", "officina_diagram_d1", ""),
            ("guest_officina_diagram_d2", "officina_diagram_d2", ""),
            ("guest_officina_diagram_scale_bench", "officina_diagram_scale_bench", "--nocapture"),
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
