#!/usr/bin/env python3
"""Convert a standalone QCOW2 v2/v3 image into a sparse raw disk image."""

import argparse
import os
import struct
import sys
import zlib

QCOW2_MAGIC = b"QFI\xfb"
OFF_MASK = 0x00FF_FFFF_FFFF_FE00


def parse_size(spec: str) -> int:
    """Parse an integer byte size or K/M/G/T-suffixed size string."""
    s = spec.strip()
    if not s:
        raise ValueError("empty size specification")
    mults = {"K": 1024, "M": 1024**2, "G": 1024**3, "T": 1024**4}
    suffix = s[-1].upper()
    if suffix in mults:
        val = int(s[:-1], 10) * mults[suffix]
    else:
        val = int(s, 10)
    if val < 0:
        raise ValueError(f"negative size: {spec}")
    return val


def convert_qcow2_to_raw(src_path: str, dst_path: str, min_size: int = 0) -> int:
    """Convert standalone QCOW2 `src_path` to sparse raw `dst_path`, returning virtual size."""
    dst_dir = os.path.dirname(os.path.abspath(dst_path)) or "."
    os.makedirs(dst_dir, exist_ok=True)
    tmp_path = f"{dst_path}.tmp.{os.getpid()}"

    try:
        with open(src_path, "rb") as src:
            hdr = src.read(112)
            if len(hdr) < 72 or hdr[:4] != QCOW2_MAGIC:
                raise ValueError(f"{src_path}: not a QCOW2 image")

            (
                _magic,
                version,
                _backing_offset,
                backing_size,
                cluster_bits,
                virtual_size,
                crypt_method,
                l1_size,
                l1_table_offset,
            ) = struct.unpack(">4sIQIIQIIQ", hdr[:48])

            if version not in (2, 3):
                raise ValueError(f"{src_path}: unsupported QCOW2 version {version}")
            if backing_size != 0:
                raise ValueError(f"{src_path}: backing files are not supported")
            if crypt_method != 0:
                raise ValueError(f"{src_path}: encrypted images are not supported")
            if not (9 <= cluster_bits <= 21):
                raise ValueError(f"{src_path}: invalid cluster_bits={cluster_bits}")

            if version == 3:
                if len(hdr) < 104:
                    raise ValueError(f"{src_path}: truncated QCOW2 v3 header")
                incompat = struct.unpack(">Q", hdr[72:80])[0]
                header_len = struct.unpack(">I", hdr[100:104])[0]
                # Bit 0 (dirty) is benign for read-only cluster walking; bit 3 is compression_type.
                if incompat & ~((1 << 0) | (1 << 3)):
                    raise ValueError(
                        f"{src_path}: unsupported v3 incompatible features 0x{incompat:x}"
                    )
                if incompat & (1 << 3):
                    if header_len < 105 or len(hdr) < 105:
                        raise ValueError(f"{src_path}: missing compression_type in v3 header")
                    if hdr[104] != 0:
                        raise ValueError(
                            f"{src_path}: unsupported compression_type={hdr[104]} (only zlib=0)"
                        )

            cluster_size = 1 << cluster_bits
            l2_entries = cluster_size // 8
            csize_shift = 62 - (cluster_bits - 8)
            csize_mask = (1 << (cluster_bits - 8)) - 1
            coffset_mask = (1 << csize_shift) - 1
            zero_cluster = b"\x00" * cluster_size

            src.seek(l1_table_offset)
            l1_raw = src.read(l1_size * 8)
            if len(l1_raw) != l1_size * 8:
                raise ValueError(f"{src_path}: truncated L1 table")
            l1_table = struct.unpack(f">{l1_size}Q", l1_raw)

            with open(tmp_path, "wb") as out:
                for l1_idx, l1_entry in enumerate(l1_table):
                    l2_offset = l1_entry & OFF_MASK
                    if l2_offset == 0:
                        continue
                    src.seek(l2_offset)
                    l2_raw = src.read(cluster_size)
                    if len(l2_raw) != cluster_size:
                        raise ValueError(f"{src_path}: truncated L2 table at 0x{l2_offset:x}")
                    l2_table = struct.unpack(f">{l2_entries}Q", l2_raw)

                    base_guest_off = l1_idx * l2_entries * cluster_size
                    for l2_idx, l2_entry in enumerate(l2_table):
                        guest_off = base_guest_off + l2_idx * cluster_size
                        if guest_off >= virtual_size:
                            break
                        valid_len = min(cluster_size, virtual_size - guest_off)

                        if (l2_entry >> 62) & 1:
                            coffset = l2_entry & coffset_mask
                            nb_csectors = ((l2_entry >> csize_shift) & csize_mask) + 1
                            max_bytes = nb_csectors * 512 - (coffset & 511)
                            src.seek(coffset)
                            comp_data = src.read(max_bytes)
                            chunk = zlib.decompressobj(-15).decompress(comp_data, cluster_size)
                            if len(chunk) < valid_len:
                                raise ValueError(
                                    f"{src_path}: short compressed cluster at guest 0x{guest_off:x}"
                                )
                            chunk = chunk[:valid_len]
                        else:
                            if l2_entry & 1:
                                continue
                            host_offset = l2_entry & OFF_MASK
                            if host_offset == 0:
                                continue
                            src.seek(host_offset)
                            chunk = src.read(valid_len)
                            if len(chunk) != valid_len:
                                raise ValueError(
                                    f"{src_path}: truncated data cluster at 0x{host_offset:x}"
                                )

                        if chunk != zero_cluster[:valid_len]:
                            out.seek(guest_off)
                            out.write(chunk)

                out_size = max(virtual_size, min_size)
                out.truncate(out_size)

        os.replace(tmp_path, dst_path)
        return out_size
    except Exception:
        if os.path.exists(tmp_path):
            os.unlink(tmp_path)
        raise


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("input", help="Input standalone QCOW2 image path")
    ap.add_argument("output", help="Output raw disk image path")
    ap.add_argument("--size", help="Minimum output size (bytes or K/M/G/T suffix)")
    args = ap.parse_args()

    min_size = parse_size(args.size) if args.size else 0
    convert_qcow2_to_raw(args.input, args.output, min_size=min_size)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:
        print(f"qcow2-to-raw: error: {exc}", file=sys.stderr)
        raise SystemExit(1)
