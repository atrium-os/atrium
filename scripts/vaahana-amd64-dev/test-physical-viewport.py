"""Regression controls for stale, substituted and cross-owner desktop captures."""
import json
import runpy
import struct
import tempfile
import unittest
from pathlib import Path

from PIL import Image

oracle = runpy.run_path(str(Path(__file__).with_name("verify-physical-viewport.py")))


class ViewportCaptureTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / "viewer.txt").write_text("mode desktop\nconnections 1\nerrors 0\n")
        self.geometry = {"a": [0, 62, 400, 418], "b": [400, 62, 400, 418]}
        self.binding = {"a": {"parent": 3, "child": 5}, "b": {"parent": 4, "child": 6}}
        for name, data in (("bindings", self.binding), ("geometry", dict.fromkeys(("before", "after"), self.geometry))):
            (self.root / f"{name}.json").write_text(json.dumps(data))
        for role, version, colour in (("a", 1, (1, 0, 0)), ("a", 2, (0, 0, 1)), ("b", 1, (0, 1, 0))):
            (self.root / f"{role}-{version}.cpu.rgba64f-le").write_bytes(struct.pack("<4d", *colour, 1) * 4800)
        self.phase("before")
        self.phase("after")

    def phase(self, name, stale=False, changed_parent=False, wrong_binding=False):
        folder = self.root / name
        folder.mkdir(exist_ok=True)
        desktop = Image.new("RGBA", (800, 600), "black")
        lines = ["errors 0", "mode desktop"]
        for role, box in oracle["boxes"](self.geometry).items():
            x, y, w, h = self.geometry[role]
            parent, child = self.binding[role].values()
            version = 2 if role == "a" and name == "after" and not stale else 1
            pixels = oracle["reference"](self.root / f"{role}-{version}.cpu.rgba64f-le")
            child_image = Image.frombytes("RGB", (80, 60), pixels).convert("RGBA")
            parent_image = Image.new("RGBA", (w, h), "white")
            if changed_parent and role == "b":
                parent_image.putpixel((0, 0), (0, 1, 2, 255))
            desktop.paste(parent_image, (x, y))
            desktop.paste(child_image, box)
            owner = parent + 1 if wrong_binding and role == "a" else parent
            lines.extend([f"placed {parent} {x} {y} {w} {h} 0 0",
                          f"placed {child} {box[0]} {box[1]} 80 60 {owner} 1"])
            for wid, image in ((child, child_image), (parent, parent_image)):
                image.save(folder / f"window-{wid}.png")
                lines.append(f"window {wid} {image.width}x{image.height} {oracle['bgra_digest'](image)}")
        lines.append(f"desktop 800x600 {oracle['bgra_digest'](desktop)}")
        (self.root / f"{name}-viewer.txt").write_text("\n".join(lines))
        for prefix in ("", "guest-"):
            desktop.save(self.root / f"{prefix}{name}.png")

    def test_display_and_isolation_controls(self):
        self.assertEqual(oracle["verify"](self.root, self.root)["changed_pixels"], {"a": 4800, "b": 0})
        for fault, reason in (("stale", "reference mismatch"), ("wrong_binding", "wrong placement"),
                              ("changed_parent", "full parent window changed")):
            with self.subTest(fault=fault):
                self.phase("after", **{fault: True})
                with self.assertRaisesRegex(ValueError, reason):
                    oracle["verify"](self.root, self.root)
        self.phase("after")
        tampered = self.root / "after/window-5.png"
        with Image.open(tampered) as original:
            swapped = original.copy()
        swapped.putpixel((0, 0), (2, 3, 4, 255))
        swapped.save(tampered)
        with self.assertRaisesRegex(ValueError, "raster disagrees"):
            oracle["verify"](self.root, self.root)


if __name__ == "__main__":
    unittest.main()
