#!/usr/bin/env python3
"""Compare held full-desktop Fenestra and guest PNGs against the independent scene oracle."""
import argparse
import hashlib
import json
import math
import struct
from pathlib import Path

from PIL import Image

DESKTOP = (800, 600)
VIEWPORT = (80, 60)
OFFSET = (16, 40)


def read_screen(path):
    with Image.open(path) as image:
        if image.format != "PNG" or image.size != DESKTOP or image.mode not in ("RGB", "RGBA"):
            raise ValueError(f"{path}: expected an 800×600 RGB(A) desktop PNG")
        if image.mode == "RGBA" and image.getchannel("A").getextrema() != (255, 255):
            raise ValueError(f"{path}: nonopaque desktop")
        return image.convert("RGB")


def display_byte(linear):
    c = max(0.0, min(linear, 1.0))
    srgb = 12.92 * c if c <= 0.0031308 else 1.055 * c ** (1 / 2.4) - 0.055
    return math.floor(srgb * 255 + 0.5)


def reference(path):
    width, height = VIEWPORT
    if path.stat().st_size != width * height * 32:
        raise ValueError(f"{path}: incomplete f64 reference")
    rgb = bytearray()
    for r, g, b, a in struct.iter_unpack("<4d", path.read_bytes()):
        if a != 1 or not all(map(math.isfinite, (r, g, b))):
            raise ValueError(f"{path}: invalid radiance or opacity")
        rgb.extend(map(display_byte, (r, g, b)))
    return bytes(rgb)


def boxes(parents):
    result = {}
    for role in ("a", "b"):
        rect = parents[role]
        if len(rect) != 4 or any(type(v) is not int for v in rect):
            raise ValueError(f"{role}: invalid parent rectangle {rect}")
        x, y, w, h = rect
        dx, dy = OFFSET
        vw, vh = VIEWPORT
        if min(x, y) < 0 or x + w > DESKTOP[0] or y + h > DESKTOP[1]:
            raise ValueError(f"{role}: parent outside desktop {rect}")
        if dx + vw > w or dy + vh > h:
            raise ValueError(f"{role}: viewport outside parent {rect}")
        result[role] = (x + dx, y + dy, x + dx + vw, y + dy + vh)
    a, b = result.values()
    if max(a[0], b[0]) < min(a[2], b[2]) and max(a[1], b[1]) < min(a[3], b[3]):
        raise ValueError("overlapping displayed viewports")
    return result


def different_pixels(left, right):
    return sum(left[i:i+3] != right[i:i+3] for i in range(0, len(left), 3))


def bgra_digest(image):
    return hashlib.sha256(image.convert("RGBA").tobytes("raw", "BGRA")).hexdigest()


def viewer_report(path, remote):
    lines = path.read_text().splitlines()
    if "mode desktop" not in lines or "errors 0" not in lines:
        raise ValueError(f"{path}: expected an intact whole-desktop session")
    digest = bgra_digest(remote)
    if f"desktop {remote.width}x{remote.height} {digest}" not in lines:
        raise ValueError(f"{path}: full desktop does not match viewer receipt")
    placed = {}
    windows = {}
    for line in lines:
        if line.startswith("placed "):
            surface, x, y, w, h, parent, kind = map(int, line.split()[1:])
            if surface in placed:
                raise ValueError(f"{path}: duplicate surface {surface}")
            placed[surface] = (x, y, w, h, parent, kind)
        elif line.startswith("window "):
            _, surface, size, sha = line.split()
            wid = int(surface)
            if wid in windows:
                raise ValueError(f"{path}: duplicate window raster {wid}")
            windows[wid] = (size, sha)
    return placed, windows


def raster(folder, wid, size, receipts):
    with Image.open(folder / f"window-{wid}.png") as image:
        if image.format != "PNG" or image.size != size or image.mode != "RGBA":
            raise ValueError(f"window {wid}: invalid viewer raster")
        sha = bgra_digest(image)
        if receipts.get(wid) != (f"{image.width}x{image.height}", sha):
            raise ValueError(f"window {wid}: raster disagrees with viewer receipt")
        return image.copy(), sha


def compare(label, got, want):
    errors = [abs(x - y) for x, y in zip(got, want, strict=True)]
    peak = max(errors)
    rmse = math.sqrt(sum(x*x for x in errors) / len(errors))
    if peak > 1 or rmse > 0.5:
        raise ValueError(f"{label}: reference mismatch, max {peak} RGB codes, RMSE {rmse:.4f}")
    return {"max_rgb_error": peak, "rmse_rgb": rmse,
            "pixels_differing_from_reference": different_pixels(got, want),
            "displayed_rgb_sha256": hashlib.sha256(got).hexdigest()}


def verify(captures, refs):
    session = (captures / "viewer.txt").read_text().splitlines()
    if "connections 1" not in session or "errors 0" not in session or "mode desktop" not in session:
        raise ValueError("expected a single uninterrupted whole-desktop viewer connection")
    geometry = json.loads((captures / "geometry.json").read_text())
    bindings = json.loads((captures / "bindings.json").read_text())
    ids = [bindings[r][k] for r in ("a", "b") for k in ("parent", "child")]
    if any(type(i) is not int or i < 1 for i in ids) or len(set(ids)) != 4:
        raise ValueError("expected four distinct compositor surface IDs")
    report = {}
    displayed = {}
    for phase, version in (("before", 1), ("after", 2)):
        remote = read_screen(captures / f"{phase}.png")
        local = read_screen(captures / f"guest-{phase}.png")
        placed, windows = viewer_report(captures / f"{phase}-viewer.txt", remote)
        report[phase] = {}
        for role, box in boxes(geometry[phase]).items():
            label = f"{phase}/{role}"
            parent, child = bindings[role]["parent"], bindings[role]["child"]
            if placed.get(parent) != (*geometry[phase][role], 0, 0):
                raise ValueError(f"{label}: Fenestra parent differs from compositor geometry")
            if placed.get(child) != (*box[:2], *VIEWPORT, parent, 1):
                raise ValueError(f"{label}: Fenestra slot has wrong placement or parent")
            _, parent_sha = raster(captures / phase, parent, placed[parent][2:4], windows)
            child_frame, _ = raster(captures / phase, child, VIEWPORT, windows)
            scene_version = version if role == "a" else 1
            want = reference(refs / f"{role}-{scene_version}.cpu.rgba64f-le")
            got = remote.crop(box).tobytes()
            if child_frame.getchannel("A").getextrema() != (255, 255) or child_frame.convert("RGB").tobytes() != got:
                raise ValueError(f"{label}: desktop crop differs from opaque child raster")
            if local.crop(box).tobytes() != got:
                raise ValueError(f"{label}: guest and Fenestra viewport bytes differ")
            report[phase][role] = {"scene_version": scene_version, "crop_ltrb": box, "parent_bgra_sha256": parent_sha,
                                   **compare(label, got, want)}
            displayed[phase, role] = got
    movement = different_pixels(displayed["before", "a"], displayed["after", "a"])
    b_change = different_pixels(displayed["before", "b"], displayed["after", "b"])
    if movement < 500 or b_change:
        raise ValueError(f"camera/isolation control failed: A changed {movement} pixels, B {b_change}")
    if report["before"]["b"]["parent_bgra_sha256"] != report["after"]["b"]["parent_bgra_sha256"]:
        raise ValueError("B's full parent window changed")
    report["changed_pixels"] = {"a": movement, "b": b_change}
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", type=Path, help="held PNGs and measured parent geometry.json")
    parser.add_argument("references", type=Path, help="guest comparison/ directory with f64 oracle frames")
    args = parser.parse_args()
    print(json.dumps(verify(args.captures, args.references), indent=2))
