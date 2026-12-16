#!/usr/bin/env python3
"""Select Miri or Kani verification suites affected by changed files.

Parses registered suites directly from scripts/miri-check.sh and
scripts/kani-check.sh and walks Cargo.toml files across the repository
to compute transitive reverse path dependencies.
"""

from __future__ import annotations

import argparse
import os
import re
import shlex
import subprocess
import sys
import tomllib
from collections import deque
from pathlib import Path

SKIP_WALK_DIRS = frozenset({
    ".git",
    "target",
    "scratch",
    "freebsd-src",
    "sysroot",
    "sysroot-amd64",
    "node_modules",
})

GLOBAL_INFRA_PATHS = frozenset({
    "rust-toolchain.toml",
    "scripts/lib/gate.sh",
    "scripts/verif-select.py",
    ".github/workflows/rust-verification.yml",
})

TOOL_SCRIPT_PATHS = {
    "miri": "scripts/miri-check.sh",
    "kani": "scripts/kani-check.sh",
}

ENV_PREFIX_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=.*$")


def join_continuations(text: str) -> list[str]:
    lines: list[str] = []
    buf: list[str] = []
    for raw in text.splitlines():
        if raw.endswith("\\"):
            buf.append(raw[:-1])
        else:
            if buf:
                buf.append(raw)
                lines.append(" ".join(buf))
                buf.clear()
            else:
                lines.append(raw)
    if buf:
        lines.append(" ".join(buf))
    return lines


def extract_pkg_flag(tokens: list[str]) -> str | None:
    for idx, tok in enumerate(tokens):
        if tok in ("-p", "--package") and idx + 1 < len(tokens):
            return tokens[idx + 1]
    return None


def parse_miri_suites(repo_root: Path) -> list[tuple[str, str, str | None]]:
    script = repo_root / "scripts" / "miri-check.sh"
    suites: list[tuple[str, str, str | None]] = []
    pat = re.compile(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*run_miri_crate(?:\s|$)")
    for line in join_continuations(script.read_text(encoding="utf-8")):
        s = line.strip()
        if not s or s.startswith("#") or s.startswith("run_miri_crate()"):
            continue
        if not pat.match(s):
            continue
        toks = shlex.split(s)
        while toks and ENV_PREFIX_RE.match(toks[0]):
            toks.pop(0)
        if len(toks) < 4 or toks[0] != "run_miri_crate":
            continue
        name = toks[1]
        workdir = toks[2]
        prefix = "$REPO_ROOT/"
        if workdir == "$REPO_ROOT":
            rel_dir = ""
        elif workdir.startswith(prefix):
            rel_dir = workdir[len(prefix) :].rstrip("/")
        else:
            continue
        pkg = extract_pkg_flag(toks[4:])
        suites.append((name, rel_dir, pkg))
    return suites


def parse_kani_suites(repo_root: Path) -> list[tuple[str, str, str | None]]:
    script = repo_root / "scripts" / "kani-check.sh"
    suites: list[tuple[str, str, str | None]] = []
    pat = re.compile(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*run_kani_crate(?:\s|$)")
    for line in join_continuations(script.read_text(encoding="utf-8")):
        s = line.strip()
        if not s or s.startswith("#") or s.startswith("run_kani_crate()"):
            continue
        if not pat.match(s):
            continue
        toks = shlex.split(s)
        while toks and ENV_PREFIX_RE.match(toks[0]):
            toks.pop(0)
        if len(toks) < 4 or toks[0] != "run_kani_crate":
            continue
        name = toks[1]
        manifest = toks[2]
        if "$VAAHANA_ROOT" in manifest:
            continue
        prefix = "$ROOT/"
        suffix = "/Cargo.toml"
        if not (manifest.startswith(prefix) and manifest.endswith(suffix)):
            continue
        rel_dir = manifest[len(prefix) : -len(suffix)].rstrip("/")
        pkg = extract_pkg_flag(toks[4:])
        suites.append((name, rel_dir, pkg))
    return suites


def rel_posix(repo_root: Path, path: Path) -> str | None:
    try:
        rel = path.resolve().relative_to(repo_root.resolve())
    except ValueError:
        return None
    s = rel.as_posix()
    return "" if s == "." else s


def iter_dep_specs(table: object) -> list[tuple[str, dict]]:
    if not isinstance(table, dict):
        return []
    return [(k, v) for k, v in table.items() if isinstance(v, dict)]


def build_repo_graph(
    repo_root: Path,
) -> tuple[
    dict[str, str],
    dict[str, dict[str, str]],
    dict[str, set[str]],
    dict[str, set[str]],
]:
    pkg_dir_by_name: dict[str, str] = {}
    packages: dict[str, tuple[str, dict]] = {}
    workspaces: dict[str, dict] = {}

    for dirpath, dirnames, filenames in os.walk(repo_root):
        dirnames[:] = [d for d in dirnames if d not in SKIP_WALK_DIRS]
        if "Cargo.toml" not in filenames:
            continue
        manifest_path = Path(dirpath) / "Cargo.toml"
        rel = rel_posix(repo_root, Path(dirpath))
        if rel is None:
            continue
        try:
            with manifest_path.open("rb") as f:
                data = tomllib.load(f)
        except Exception as exc:  # pragma: no cover - defensive
            print(f"verif-select: failed parsing {manifest_path}: {exc}", file=sys.stderr)
            raise
        if "package" in data and isinstance(data["package"], dict):
            name = data["package"].get("name")
            if isinstance(name, str):
                pkg_dir_by_name[name] = rel
                packages[rel] = (name, data)
        if "workspace" in data and isinstance(data["workspace"], dict):
            workspaces[rel] = data["workspace"]

    ws_members: dict[str, dict[str, str]] = {}
    ws_deps_by_ws: dict[str, dict[str, str]] = {}
    for ws_rel, ws in workspaces.items():
        ws_abs = (repo_root / ws_rel) if ws_rel else repo_root
        excludes = set(ws.get("exclude", []) or [])
        members_map: dict[str, str] = {}
        for pat in ws.get("members", []) or []:
            for candidate in ws_abs.glob(pat):
                cand_rel = rel_posix(repo_root, candidate)
                if cand_rel is None:
                    continue
                try:
                    sub_rel = candidate.resolve().relative_to(ws_abs.resolve()).as_posix()
                except ValueError:
                    sub_rel = ""
                if sub_rel in excludes:
                    continue
                if cand_rel in packages:
                    members_map[packages[cand_rel][0]] = cand_rel
        # Also include packages nested inside ws if ws had package directly.
        if ws_rel in packages:
            members_map[packages[ws_rel][0]] = ws_rel
        ws_members[ws_rel] = members_map

        ws_dep_paths: dict[str, str] = {}
        for dep_name, spec in iter_dep_specs(ws.get("dependencies")):
            pkg_key = spec.get("package", dep_name)
            if isinstance(spec.get("path"), str):
                dep_rel = rel_posix(repo_root, ws_abs / spec["path"])
                if dep_rel is not None:
                    ws_dep_paths[dep_name] = dep_rel
                    ws_dep_paths[pkg_key] = dep_rel
        ws_deps_by_ws[ws_rel] = ws_dep_paths

    def find_enclosing_ws(pkg_rel: str) -> str | None:
        best: str | None = None
        for ws_rel, mems in ws_members.items():
            if pkg_rel in mems.values():
                if best is None or len(ws_rel) > len(best):
                    best = ws_rel
        return best

    rev_deps: dict[str, set[str]] = {}
    for pkg_rel, (_pkg_name, data) in packages.items():
        pkg_abs = (repo_root / pkg_rel) if pkg_rel else repo_root
        enclosing_ws = find_enclosing_ws(pkg_rel)
        ws_deps = ws_deps_by_ws.get(enclosing_ws, {}) if enclosing_ws is not None else {}

        dep_tables: list[object] = [
            data.get("dependencies"),
            data.get("dev-dependencies"),
            data.get("build-dependencies"),
        ]
        target_tbl = data.get("target")
        if isinstance(target_tbl, dict):
            for tspec in target_tbl.values():
                if isinstance(tspec, dict):
                    dep_tables.append(tspec.get("dependencies"))
                    dep_tables.append(tspec.get("dev-dependencies"))
                    dep_tables.append(tspec.get("build-dependencies"))

        for tbl in dep_tables:
            for dep_key, spec in iter_dep_specs(tbl):
                dep_rel: str | None = None
                if isinstance(spec.get("path"), str):
                    dep_rel = rel_posix(repo_root, pkg_abs / spec["path"])
                elif spec.get("workspace") is True:
                    dep_rel = ws_deps.get(dep_key) or pkg_dir_by_name.get(spec.get("package", dep_key))
                if dep_rel is not None and dep_rel != pkg_rel:
                    rev_deps.setdefault(dep_rel, set()).add(pkg_rel)

    all_package_dirs = set(packages.keys())
    ws_member_dirs = {ws: set(mems.values()) for ws, mems in ws_members.items()}
    return (
        {pkg: d for pkg, d in pkg_dir_by_name.items()},
        ws_members,
        ws_member_dirs,
        rev_deps,
    )


def resolve_suite_crate_dir(
    rel_dir: str,
    pkg: str | None,
    ws_members: dict[str, dict[str, str]],
    pkg_dir_by_name: dict[str, str],
) -> str:
    if pkg is not None:
        mems = ws_members.get(rel_dir)
        if mems and pkg in mems:
            return mems[pkg]
        if pkg in pkg_dir_by_name:
            return pkg_dir_by_name[pkg]
    return rel_dir


def normalize_changed(paths: list[str]) -> list[str]:
    out: list[str] = []
    for raw in paths:
        s = raw.strip().replace("\\", "/")
        if not s:
            continue
        while s.startswith("./"):
            s = s[2:]
        out.append(s)
    return out


def select_suites(
    repo_root: Path,
    tool: str,
    changed_files: list[str],
    max_selective: int,
) -> list[str] | str:
    if not changed_files:
        return "NONE"

    tool_script = TOOL_SCRIPT_PATHS[tool]
    for path in changed_files:
        if path in GLOBAL_INFRA_PATHS or path == tool_script:
            return "ALL"

    suites = parse_miri_suites(repo_root) if tool == "miri" else parse_kani_suites(repo_root)
    pkg_dir_by_name, ws_members, ws_member_dirs, rev_deps = build_repo_graph(repo_root)

    suite_entries = [
        (name, resolve_suite_crate_dir(rel_dir, pkg, ws_members, pkg_dir_by_name))
        for name, rel_dir, pkg in suites
    ]

    candidate_pkg_dirs = set(pkg_dir_by_name.values()) | {cdir for _, cdir in suite_entries}
    # Sort longest-first so nested workspace members take precedence over parent dirs.
    sorted_pkg_dirs = sorted((d for d in candidate_pkg_dirs if d), key=lambda s: (-len(s), s))

    affected: set[str] = set()
    for path in changed_files:
        matched_pkg: str | None = None
        for pdir in sorted_pkg_dirs:
            if path == pdir or path.startswith(pdir + "/"):
                matched_pkg = pdir
                break
        if matched_pkg is not None:
            affected.add(matched_pkg)

        # Workspace Cargo.toml / Cargo.lock edits affect every member of that workspace.
        if "/" in path:
            parent, base = path.rsplit("/", 1)
        else:
            parent, base = "", path
        if base in ("Cargo.toml", "Cargo.lock") and parent in ws_member_dirs:
            affected.update(ws_member_dirs[parent])

    if not affected:
        return "NONE"

    # Transitive reverse-dependency closure.
    queue: deque[str] = deque(sorted(affected))
    while queue:
        cur = queue.popleft()
        for dep in rev_deps.get(cur, ()):
            if dep not in affected:
                affected.add(dep)
                queue.append(dep)

    selected = [name for name, cdir in suite_entries if cdir in affected]
    if not selected:
        return "NONE"
    if max_selective > 0 and len(selected) > max_selective:
        return "ALL"
    return selected


def git_changed_files(repo_root: Path, base_ref: str) -> list[str] | None:
    if not base_ref or set(base_ref) == {"0"}:
        return None
    proc = subprocess.run(
        ["git", "-C", str(repo_root), "diff", "--name-only", f"{base_ref}..HEAD"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout.splitlines()


def main() -> int:
    ap = argparse.ArgumentParser(description="Select Miri/Kani suites for changed files.")
    ap.add_argument("--tool", required=True, choices=("miri", "kani"))
    grp = ap.add_mutually_exclusive_group(required=True)
    grp.add_argument("--changed-from", metavar="REF")
    grp.add_argument("--changed-files", nargs="+", metavar="PATH")
    grp.add_argument("--stdin", action="store_true")
    ap.add_argument("--max-selective", type=int, default=0)
    ap.add_argument("--format", choices=("csv", "lines"), default="csv")
    args = ap.parse_args()

    repo_root = Path(__file__).resolve().parent.parent

    if args.changed_from is not None:
        raw_paths = git_changed_files(repo_root, args.changed_from)
        if raw_paths is None:
            print("ALL")
            return 0
    elif args.stdin:
        raw_paths = sys.stdin.read().splitlines()
    else:
        raw_paths = args.changed_files or []

    res = select_suites(repo_root, args.tool, normalize_changed(raw_paths), args.max_selective)
    if res == "ALL" or res == "NONE":
        print(res)
    elif args.format == "csv":
        print(",".join(res))
    else:
        print("\n".join(res))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
