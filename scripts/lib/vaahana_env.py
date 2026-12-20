"""Shared Vaahana binary and UEFI firmware discovery for Atrium Python scripts."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
from typing import Iterable


def _candidate_homes(atrium_root: Path | None = None) -> list[Path]:
    homes: list[Path] = []
    seen: set[Path] = set()

    def add(p: Path | None) -> None:
        if p is not None and p not in seen:
            seen.add(p)
            homes.append(p)

    env_home = os.environ.get("VAAHANA_HOME")
    if env_home:
        add(Path(env_home))
    if atrium_root is not None:
        add(atrium_root.resolve().parent / "vaahana")
    home = Path.home()
    add(home / "vaahana")
    add(home / "src/vaahana")
    add(home / "girivs82/vaahana")
    return homes


def resolve_vaahana_home(atrium_root: Path | None = None) -> Path:
    homes = _candidate_homes(atrium_root)
    for cand in homes:
        if (
            (cand / "Cargo.toml").is_file()
            or (cand / "guest/uefi").is_dir()
            or (cand / "target/release/vaahana").is_file()
        ):
            return cand
    return homes[0]


def resolve_vaahana_bin(atrium_root: Path | None = None) -> Path:
    env_bin = os.environ.get("VAAHANA_BIN")
    if env_bin:
        return Path(env_bin)

    env_home = os.environ.get("VAAHANA_HOME")
    if env_home:
        cand = Path(env_home) / "target/release/vaahana"
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    which = shutil.which("vaahana")
    if which:
        return Path(which)

    for root in _candidate_homes(atrium_root):
        cand = root / "target/release/vaahana"
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    return resolve_vaahana_home(atrium_root) / "target/release/vaahana"


def _uefi_dirs(atrium_root: Path | None = None, vaahana_bin: Path | None = None) -> list[Path]:
    dirs: list[Path] = []
    seen: set[Path] = set()

    def add(p: Path) -> None:
        if p not in seen:
            seen.add(p)
            dirs.append(p)

    if os.environ.get("VAAHANA_UEFI_DIR"):
        add(Path(os.environ["VAAHANA_UEFI_DIR"]))
    if os.environ.get("VAAHANA_HOME"):
        add(Path(os.environ["VAAHANA_HOME"]) / "guest/uefi")
    if os.environ.get("VAAHANA_GUEST_DIR"):
        add(Path(os.environ["VAAHANA_GUEST_DIR"]) / "uefi")

    bin_path = vaahana_bin or resolve_vaahana_bin(atrium_root)
    for bp in (bin_path, bin_path.resolve() if bin_path.exists() else None):
        if bp is None:
            continue
        bdir = bp.parent
        add(bdir / "uefi")
        add(bdir.parent / "share/vaahana/uefi")
        for anc in list(bdir.parents)[:4]:
            add(anc / "guest/uefi")

    for root in _candidate_homes(atrium_root):
        add(root / "guest/uefi")

    xdg = os.environ.get("XDG_DATA_HOME")
    if xdg:
        add(Path(xdg) / "vaahana/uefi")
    else:
        add(Path.home() / ".local/share/vaahana/uefi")
    add(Path("/usr/local/share/vaahana/uefi"))
    return dirs


def resolve_vaahana_uefi(
    names: str | Iterable[str],
    *,
    atrium_root: Path | None = None,
    env_vars: Iterable[str] = (),
    vaahana_bin: Path | None = None,
) -> Path:
    for var in env_vars:
        val = os.environ.get(var)
        if val:
            return Path(val)

    name_list = [names] if isinstance(names, str) else list(names)
    dirs = _uefi_dirs(atrium_root=atrium_root, vaahana_bin=vaahana_bin)
    for name in name_list:
        for d in dirs:
            cand = d / name
            if cand.is_file():
                return cand

    return resolve_vaahana_home(atrium_root) / "guest/uefi" / name_list[0]
