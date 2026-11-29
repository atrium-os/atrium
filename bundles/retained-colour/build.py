"""Compile the two public fixture stages and pack their exact bytes."""
import argparse
import hashlib
from pathlib import Path
import struct
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent


def build(output):
    with tempfile.TemporaryDirectory() as tmp:
        parts = [(HERE / "manifest.json").read_bytes()]
        for stage in ("expose", "swizzle"):
            spv = Path(tmp) / (stage + ".spv")
            subprocess.run(["glslangValidator", "-V", "--target-env", "vulkan1.1",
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
    build(parser.parse_args().output)
