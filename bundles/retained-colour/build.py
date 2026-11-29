"""Compile the two public fixture stages and pack their exact bytes."""
import argparse
import hashlib
import json
from pathlib import Path
import struct
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent


def build(output, commercial_fixture=False):
    with tempfile.TemporaryDirectory() as tmp:
        parts = [(HERE / "manifest.json").read_bytes()]
        if commercial_fixture:
            manifest = json.loads(parts[0])
            manifest["name"] = "org.fixture.vendor.colour"
            manifest["passes"][1]["module"] = "preserve"
            parts[0] = json.dumps(manifest, sort_keys=True).encode()
        for stage in ("expose", "swizzle"):
            defines = ["-DPRESERVE_CHANNELS=1"] if commercial_fixture and stage == "swizzle" else []
            spv = Path(tmp) / (stage + ".spv")
            subprocess.run(["glslangValidator", "-V", "--target-env", "vulkan1.1",
                            *defines,
                            str(HERE / (stage + ".comp")), "-o", str(spv)], check=True)
            subprocess.run(["spirv-val", "--target-env", "vulkan1.1", str(spv)], check=True)
            parts.append(spv.read_bytes())
        artifact = b"F3X1" + b"".join(struct.pack("<I", len(p)) + p for p in parts)
    with output.open("xb") as stream:
        stream.write(artifact)
    print(hashlib.sha256(artifact).hexdigest())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--commercial-fixture", action="store_true")
    args = parser.parse_args()
    build(args.output, args.commercial_fixture)
