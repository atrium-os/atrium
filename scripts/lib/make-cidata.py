#!/usr/bin/env python3
"""Create an ISO 9660 + Joliet seed image with volume ID CIDATA for cloud-init."""

import argparse
import os
import re
import struct
import sys

SECTOR_SIZE = 2048
FIXED_TS = b"2026120100000000\x00"
FIXED_REC_TIME = bytes([126, 12, 1, 0, 0, 0, 0])


def both16(v: int) -> bytes:
    """Encode 16-bit integer in ISO 9660 both-byte order."""
    return struct.pack("<H", v) + struct.pack(">H", v)


def both32(v: int) -> bytes:
    """Encode 32-bit integer in ISO 9660 both-byte order."""
    return struct.pack("<I", v) + struct.pack(">I", v)


def pad_sectors(data: bytes) -> bytes:
    """Pad byte buffer up to a multiple of SECTOR_SIZE."""
    rem = len(data) % SECTOR_SIZE
    return data if rem == 0 else data + b"\x00" * (SECTOR_SIZE - rem)


def num_sectors(byte_len: int) -> int:
    """Return sector count needed for byte_len (at least 1)."""
    return max(1, (byte_len + SECTOR_SIZE - 1) // SECTOR_SIZE)


def dir_record(extent_lba: int, data_len: int, flags: int, ident: bytes) -> bytes:
    """Build a single ISO 9660 directory record (ECMA-119 section 9.1)."""
    pad = b"\x00" if len(ident) % 2 == 0 else b""
    rec_len = 33 + len(ident) + len(pad)
    if rec_len > 255:
        raise ValueError(f"directory record too long ({rec_len} bytes)")
    return (
        struct.pack("<BB", rec_len, 0)
        + both32(extent_lba)
        + both32(data_len)
        + FIXED_REC_TIME
        + struct.pack("<BBB", flags, 0, 0)
        + both16(1)
        + struct.pack("<B", len(ident))
        + ident
        + pad
    )


def pack_directory(records: list[bytes]) -> bytes:
    """Pack directory records into 2048-byte sectors without crossing boundaries."""
    out = bytearray()
    sec_used = 0
    for rec in records:
        if sec_used + len(rec) > SECTOR_SIZE:
            out.extend(b"\x00" * (SECTOR_SIZE - sec_used))
            sec_used = 0
        out.extend(rec)
        sec_used += len(rec)
    if sec_used == 0 and len(out) == 0:
        return b"\x00" * SECTOR_SIZE
    if sec_used != 0:
        out.extend(b"\x00" * (SECTOR_SIZE - sec_used))
    return bytes(out)


def sanitize_iso_name(name: str, seen: set[bytes]) -> bytes:
    """Convert filename to unique ISO 9660 Level 1 d-character identifier with ';1'."""
    base, dot, ext = name.partition(".")
    clean_base = re.sub(r"[^A-Z0-9_]", "_", base.upper())[:8] or "FILE"
    clean_ext = re.sub(r"[^A-Z0-9_]", "_", ext.upper())[:3] if dot else ""

    cand = f"{clean_base}.{clean_ext};1".encode("ascii")
    idx = 1
    while cand in seen:
        suffix = f"_{idx}"
        stem = clean_base[: max(1, 8 - len(suffix))] + suffix
        cand = f"{stem}.{clean_ext};1".encode("ascii")
        idx += 1
    seen.add(cand)
    return cand


def build_pvd(
    total_sectors: int,
    lpath_lba: int,
    mpath_lba: int,
    root_rec: bytes,
) -> bytes:
    """Build Primary Volume Descriptor (sector 16)."""
    buf = bytearray(SECTOR_SIZE)
    buf[0] = 1
    buf[1:6] = b"CD001"
    buf[6] = 1
    buf[8:40] = b"LINUX".ljust(32, b" ")
    buf[40:72] = b"CIDATA".ljust(32, b" ")
    buf[80:88] = both32(total_sectors)
    buf[120:124] = both16(1)
    buf[124:128] = both16(1)
    buf[128:132] = both16(SECTOR_SIZE)
    buf[132:140] = both32(10)
    buf[140:144] = struct.pack("<I", lpath_lba)
    buf[148:152] = struct.pack(">I", mpath_lba)
    buf[156:190] = root_rec
    for start, end in (
        (190, 318),
        (318, 446),
        (446, 574),
        (574, 702),
        (702, 739),
        (739, 776),
        (776, 813),
    ):
        buf[start:end] = b" " * (end - start)
    buf[813:830] = FIXED_TS
    buf[830:847] = FIXED_TS
    buf[847:864] = b"0" * 16 + b"\x00"
    buf[864:881] = FIXED_TS
    buf[881] = 1
    return bytes(buf)


def build_joliet_svd(
    total_sectors: int,
    lpath_lba: int,
    mpath_lba: int,
    root_rec: bytes,
) -> bytes:
    """Build Joliet UCS-2 Level 3 Supplementary Volume Descriptor (sector 17)."""
    buf = bytearray(SECTOR_SIZE)
    buf[0] = 2
    buf[1:6] = b"CD001"
    buf[6] = 1
    buf[8:40] = b"\x00 " * 16
    vol_ucs2 = "CIDATA".encode("utf-16-be")
    buf[40:72] = (vol_ucs2 + b"\x00 " * 16)[:32]
    buf[80:88] = both32(total_sectors)
    buf[88:120] = b"%/E".ljust(32, b"\x00")
    buf[120:124] = both16(1)
    buf[124:128] = both16(1)
    buf[128:132] = both16(SECTOR_SIZE)
    buf[132:140] = both32(10)
    buf[140:144] = struct.pack("<I", lpath_lba)
    buf[148:152] = struct.pack(">I", mpath_lba)
    buf[156:190] = root_rec
    for start, end in ((190, 318), (318, 446), (446, 574), (574, 702)):
        buf[start:end] = b"\x00 " * 64
    for start, end in ((702, 739), (739, 776), (776, 813)):
        buf[start:end] = (b"\x00 " * 18) + b"\x00"
    buf[813:830] = FIXED_TS
    buf[830:847] = FIXED_TS
    buf[847:864] = b"0" * 16 + b"\x00"
    buf[864:881] = FIXED_TS
    buf[881] = 1
    return bytes(buf)


def build_terminator() -> bytes:
    """Build Volume Descriptor Set Terminator (sector 18)."""
    buf = bytearray(SECTOR_SIZE)
    buf[0] = 255
    buf[1:6] = b"CD001"
    buf[6] = 1
    return bytes(buf)


def make_cidata_iso(out_path: str, input_paths: list[str]) -> None:
    """Write an ISO 9660 + Joliet image labeled CIDATA containing input_paths."""
    if not input_paths:
        raise ValueError("at least one input file is required")

    entries = []
    seen_iso: set[bytes] = set()
    seen_names: set[str] = set()
    for path in input_paths:
        name = os.path.basename(path)
        if not name or name in seen_names:
            raise ValueError(f"duplicate or invalid filename: {path}")
        seen_names.add(name)
        with open(path, "rb") as f:
            payload = f.read()
        iso_ident = sanitize_iso_name(name, seen_iso)
        joliet_ident = f"{name};1".encode("utf-16-be")
        if len(joliet_ident) > 220:
            raise ValueError(f"filename too long for Joliet: {name}")
        entries.append((iso_ident, joliet_ident, payload))

    # Fixed metadata layout for small root directories (one sector per path table).
    pvd_lpath_lba = 19
    pvd_mpath_lba = 20
    svd_lpath_lba = 21
    svd_mpath_lba = 22

    # First pass to measure directory sector counts before fixing data LBAs.
    pvd_dir_lba = 23
    dummy_pvd = [
        dir_record(pvd_dir_lba, SECTOR_SIZE, 0x02, b"\x00"),
        dir_record(pvd_dir_lba, SECTOR_SIZE, 0x02, b"\x01"),
    ] + [
        dir_record(0, len(payload), 0x00, iso_ident)
        for iso_ident, _j, payload in sorted(entries, key=lambda e: e[0])
    ]
    pvd_dir_sectors = num_sectors(len(pack_directory(dummy_pvd)))

    svd_dir_lba = pvd_dir_lba + pvd_dir_sectors
    dummy_svd = [
        dir_record(svd_dir_lba, SECTOR_SIZE, 0x02, b"\x00"),
        dir_record(svd_dir_lba, SECTOR_SIZE, 0x02, b"\x01"),
    ] + [
        dir_record(0, len(payload), 0x00, joliet_ident)
        for _i, joliet_ident, payload in sorted(entries, key=lambda e: e[1])
    ]
    svd_dir_sectors = num_sectors(len(pack_directory(dummy_svd)))

    next_lba = svd_dir_lba + svd_dir_sectors
    extents = []
    for iso_ident, joliet_ident, payload in entries:
        lba = next_lba
        secs = num_sectors(len(payload))
        next_lba += secs
        extents.append((iso_ident, joliet_ident, payload, lba))
    total_sectors = next_lba

    pvd_dir_len = pvd_dir_sectors * SECTOR_SIZE
    svd_dir_len = svd_dir_sectors * SECTOR_SIZE

    pvd_recs = [
        dir_record(pvd_dir_lba, pvd_dir_len, 0x02, b"\x00"),
        dir_record(pvd_dir_lba, pvd_dir_len, 0x02, b"\x01"),
    ] + [
        dir_record(lba, len(payload), 0x00, iso_ident)
        for iso_ident, _j, payload, lba in sorted(extents, key=lambda e: e[0])
    ]
    pvd_dir_bytes = pack_directory(pvd_recs)

    svd_recs = [
        dir_record(svd_dir_lba, svd_dir_len, 0x02, b"\x00"),
        dir_record(svd_dir_lba, svd_dir_len, 0x02, b"\x01"),
    ] + [
        dir_record(lba, len(payload), 0x00, joliet_ident)
        for _i, joliet_ident, payload, lba in sorted(extents, key=lambda e: e[1])
    ]
    svd_dir_bytes = pack_directory(svd_recs)

    pvd_root_rec = dir_record(pvd_dir_lba, len(pvd_dir_bytes), 0x02, b"\x00")
    svd_root_rec = dir_record(svd_dir_lba, len(svd_dir_bytes), 0x02, b"\x00")

    def pt_l(lba: int) -> bytes:
        return pad_sectors(struct.pack("<BBIH2s", 1, 0, lba, 1, b"\x00\x00"))

    def pt_m(lba: int) -> bytes:
        return pad_sectors(struct.pack(">BBIH2s", 1, 0, lba, 1, b"\x00\x00"))

    out_dir = os.path.dirname(os.path.abspath(out_path)) or "."
    os.makedirs(out_dir, exist_ok=True)
    tmp_path = f"{out_path}.tmp.{os.getpid()}"
    try:
        with open(tmp_path, "wb") as out:
            out.write(b"\x00" * (16 * SECTOR_SIZE))
            out.write(build_pvd(total_sectors, pvd_lpath_lba, pvd_mpath_lba, pvd_root_rec))
            out.write(build_joliet_svd(total_sectors, svd_lpath_lba, svd_mpath_lba, svd_root_rec))
            out.write(build_terminator())
            out.write(pt_l(pvd_dir_lba))
            out.write(pt_m(pvd_dir_lba))
            out.write(pt_l(svd_dir_lba))
            out.write(pt_m(svd_dir_lba))
            out.write(pvd_dir_bytes)
            out.write(svd_dir_bytes)
            for _i, _j, payload, _lba in extents:
                out.write(pad_sectors(payload) if payload else b"\x00" * SECTOR_SIZE)
        os.replace(tmp_path, out_path)
    except Exception:
        if os.path.exists(tmp_path):
            os.unlink(tmp_path)
        raise


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("output", help="Output ISO image path")
    ap.add_argument("files", nargs="+", help="Seed files (e.g., meta-data user-data)")
    args = ap.parse_args()
    make_cidata_iso(args.output, args.files)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Exception as exc:
        print(f"make-cidata: error: {exc}", file=sys.stderr)
        raise SystemExit(1)
