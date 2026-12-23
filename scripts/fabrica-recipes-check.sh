#!/bin/sh
# fabrica-recipes-check.sh: host CI validator for recipes/** (first-party app +
# system recipes, declarative recipes/sets/*.toml, runnable C/CMake/Meson
# examples) and the two-build Fabrica -> Opifex -> catalog-repo/publish.sh
# release pipeline.
#
# Checks:
#   1. Builds `fabrica` and `opifex` once from `portcullis/Cargo.toml`.
#   2. Discovers every `recipes/**/recipe.toml` (>= 83 recipes: >= 20 app +
#      >= 61 system + >= 2 examples) and every `recipes/sets/*.toml` (>= 11 sets).
#   3. Validates every discovered recipe with `fabrica check --enforce-license`
#      and `fabrica jail-plan` (`vnet = new`, `devfs_ruleset = 22`).
#   4. Verifies every first-party `recipes/org.atrium.*/recipe.toml` against:
#      - `fabrica provenance --enforce-license` (`<= 8192` bytes for `app`;
#        fail-closed refusal for `system`),
#      - actual `<subdir>/Cargo.lock` SHA-256 AND every
#        `[[build.extra_crates]].lock_sha256`,
#      - for `app`: `<subdir>/<manifest>` (`[app].id`, `[app].version`,
#        `[app].entry` + `[[workers]].entry` + optional `[roles.app-settings].entry`)
#        and `<subdir>/Cargo.toml` package/bins/license;
#      - for `system`: empty `[build].manifest`, `[build].package` + `bins` +
#        optional `lib`/`soname`/`output.{libs,static_libs}` + `no_std_static` +
#        `[[build.extra_crates]]` package/bins + version/license parity against
#        `Cargo.toml`.
#   5. Validates every `recipes/sets/*.toml` with `fabrica check-set
#      --enforce-license`, verifies `all.toml` == `system-services.toml` U
#      `desktop-apps.toml` == all discovered first-party recipes, and checks
#      `bootstrap-userspace.toml` parity with `scripts/bootstrap-atrium.sh`
#      (zero binary filename collisions).
#   6. Runs live two-directory `fabrica repro-check` and `fabrica build` on both
#      `recipes/examples/hello-cmake` and `recipes/examples/hello-meson`,
#      executing each built binary to confirm `-ffile-prefix-map` (`/src/main.c`)
#      and private `$ORIGIN/../lib` shared library loading plus `components.index`.
#   7. Runs a full two-build `fabrica` -> `opifex sign --expect` -> `opifex archive`
#      -> `portcullis/opifex/catalog-repo/publish.sh` pipeline against a local
#      ephemeral Python HTTPS server with a self-signed TLS cert (`CURL_CA_BUNDLE`),
#      including positive and negative `EXPECT_LIST` / `REQUIRE_SOURCE=1` controls
#      and end-to-end catalog sync verification.

set -eu
LC_ALL=C
export LC_ALL

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd)
PUBLISH_SH="$REPO/portcullis/opifex/catalog-repo/publish.sh"

. "$SCRIPT_DIR/lib/gate.sh"
gate_begin fabrica-recipes 444

WORK=$(mktemp -d)
HTTPS_PID=""
CLEANED=0

cleanup() {
    [ "$CLEANED" -eq 0 ] || return 0
    CLEANED=1
    if [ -n "$HTTPS_PID" ]; then
        kill "$HTTPS_PID" 2>/dev/null || true
        wait "$HTTPS_PID" 2>/dev/null || true
        HTTPS_PID=""
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

for tool in cargo cmake meson ninja openssl curl python3; do
    command -v "$tool" >/dev/null 2>&1 || gate_abort "missing required host tool: $tool"
done
[ -f "$PUBLISH_SH" ] || gate_abort "missing $PUBLISH_SH"

file_sha256() {
    (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | awk '{print $1}'
}

file_size() {
    wc -c < "$1" | tr -d '[:space:]'
}

echo "=== 1. Building fabrica and opifex"
if cargo build --locked --manifest-path "$REPO/portcullis/Cargo.toml" \
    -p fabrica -p opifex --bin fabrica --bin opifex >"$WORK/cargo-build.log" 2>&1; then
    TARGET_ROOT=${CARGO_TARGET_DIR:-$REPO/portcullis/target}
    FABRICA="$TARGET_ROOT/debug/fabrica"
    OPIFEX="$TARGET_ROOT/debug/opifex"
    if [ ! -x "$FABRICA" ] || [ ! -x "$OPIFEX" ]; then
        FABRICA="$REPO/portcullis/target/debug/fabrica"
        OPIFEX="$REPO/portcullis/target/debug/opifex"
    fi
    if [ -x "$FABRICA" ] && [ -x "$OPIFEX" ]; then
        ok "built fabrica and opifex binaries"
    else
        gate_abort "cargo build succeeded but binaries missing under $TARGET_ROOT/debug"
    fi
else
    cat "$WORK/cargo-build.log" >&2
    gate_abort "cargo build failed for fabrica/opifex"
fi

echo "=== 2. Discovering recipes and sets under recipes/"
find "$REPO/recipes" -name recipe.toml -type f | LC_ALL=C sort > "$WORK/all_recipes.list"
find "$REPO/recipes" -maxdepth 2 -path "$REPO/recipes/org.atrium.*/recipe.toml" -type f \
    | LC_ALL=C sort > "$WORK/first_party.list"
find "$REPO/recipes/sets" -maxdepth 1 -name '*.toml' -type f \
    | LC_ALL=C sort > "$WORK/sets.list"

recipe_count=$(wc -l < "$WORK/all_recipes.list" | tr -d '[:space:]')
first_party_count=$(wc -l < "$WORK/first_party.list" | tr -d '[:space:]')
set_count=$(wc -l < "$WORK/sets.list" | tr -d '[:space:]')

if [ "$recipe_count" -ge 83 ] && [ "$first_party_count" -ge 81 ]; then
    ok "discovered $recipe_count recipes ($first_party_count first-party, $((recipe_count - first_party_count)) examples)"
else
    gate_abort "expected >= 83 recipes (>= 81 first-party), found $recipe_count ($first_party_count first-party)"
fi

if [ "$set_count" -ge 11 ]; then
    ok "discovered $set_count recipe sets under recipes/sets/"
else
    gate_abort "expected >= 11 recipe sets under recipes/sets/, found $set_count"
fi

EXPECTED_CHECKS=$((1 + 2 + recipe_count * 2 + first_party_count * 3 + set_count + 2 + 8 + 11))
if [ "$EXPECTED_CHECKS" -gt "$GATE_EXPECT" ]; then
    GATE_EXPECT=$EXPECTED_CHECKS
fi

echo "=== 3. Validating every discovered recipe (check + jail-plan)"
while IFS= read -r recipe; do
    rel=${recipe#"$REPO/"}
    if "$FABRICA" check "$recipe" --enforce-license >"$WORK/check.out" 2>&1; then
        ok "check --enforce-license: $rel"
    else
        bad "check --enforce-license: $rel ($(tr '\n' ' ' < "$WORK/check.out"))"
    fi

    if "$FABRICA" jail-plan "$recipe" >"$WORK/jail.out" 2>&1 \
        && grep -q 'vnet = new' "$WORK/jail.out" \
        && grep -q 'devfs_ruleset = 22' "$WORK/jail.out"; then
        ok "jail-plan (vnet=new, devfs_ruleset=22): $rel"
    else
        bad "jail-plan: $rel ($(tr '\n' ' ' < "$WORK/jail.out"))"
    fi
done < "$WORK/all_recipes.list"

echo "=== 4. Verifying all first-party recipes against repo metadata, lockfiles, and provenance"
while IFS= read -r recipe; do
    rel=${recipe#"$REPO/"}
    pkg_kind=$(python3 - "$recipe" <<'PYEOF'
import pathlib, sys, tomllib
rec = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
print(rec["package"]["kind"])
PYEOF
)
    if [ "$pkg_kind" = "system" ]; then
        if "$FABRICA" provenance "$recipe" --enforce-license >"$WORK/prov.toml" 2>"$WORK/prov.err"; then
            bad "provenance unexpectedly succeeded for system recipe: $rel"
        elif grep -q 'not supported for package kind "system"' "$WORK/prov.err"; then
            ok "provenance fails closed for kind=system: $rel"
        else
            bad "provenance failed for wrong reason on system recipe: $rel ($(tr '\n' ' ' < "$WORK/prov.err"))"
        fi
    else
        if "$FABRICA" provenance "$recipe" --enforce-license >"$WORK/prov.toml" 2>"$WORK/prov.err"; then
            psz=$(file_size "$WORK/prov.toml")
            if [ "$psz" -ge 1 ] && [ "$psz" -le 8192 ]; then
                ok "provenance ($psz bytes <= 8192): $rel"
            else
                bad "provenance size out of range ($psz bytes): $rel"
            fi
        else
            bad "provenance failed: $rel ($(tr '\n' ' ' < "$WORK/prov.err"))"
        fi
    fi

    if python3 - "$REPO" "$recipe" <<'PYEOF' >"$WORK/lock.err" 2>&1
import hashlib
import pathlib
import sys
import tomllib

repo = pathlib.Path(sys.argv[1])
recipe_path = pathlib.Path(sys.argv[2])
rec = tomllib.loads(recipe_path.read_text(encoding="utf-8"))
subdir = rec.get("source", {}).get("subdir")
if not subdir:
    raise SystemExit("missing [source].subdir")

checks = [(subdir, rec["source"]["lock_sha256"])]
for ec in rec.get("build", {}).get("extra_crates", []):
    checks.append((ec["subdir"], ec["lock_sha256"]))

for sub, expected in checks:
    lock_path = repo / sub / "Cargo.lock"
    if not lock_path.is_file():
        raise SystemExit(f"missing {lock_path}")
    actual = hashlib.sha256(lock_path.read_bytes()).hexdigest()
    if actual != expected:
        raise SystemExit(f"{sub}/Cargo.lock sha256 mismatch: recipe={expected} actual={actual}")
PYEOF
    then
        ok "Cargo.lock sha256 matches (primary + extra_crates): $rel"
    else
        bad "Cargo.lock sha256 mismatch: $rel ($(cat "$WORK/lock.err"))"
    fi

    if python3 - "$REPO" "$recipe" <<'PYEOF' >"$WORK/meta.err" 2>&1
import pathlib
import sys
import tomllib

repo = pathlib.Path(sys.argv[1])
recipe_path = pathlib.Path(sys.argv[2])
rec = tomllib.loads(recipe_path.read_text(encoding="utf-8"))
kind = rec["package"]["kind"]
subdir = rec["source"]["subdir"]
app_dir = repo / subdir

def resolve_crate(crate_root: pathlib.Path, pkg_name: str | None):
    root_toml_path = crate_root / "Cargo.toml"
    if not root_toml_path.is_file():
        raise SystemExit(f"missing {root_toml_path}")
    root_toml = tomllib.loads(root_toml_path.read_text(encoding="utf-8"))
    ws_pkg = root_toml.get("workspace", {}).get("package", {})

    if pkg_name is None:
        if "package" not in root_toml:
            raise SystemExit(f"{root_toml_path} is a workspace; [build].package is required")
        return crate_root, root_toml, ws_pkg

    if root_toml.get("package", {}).get("name") == pkg_name:
        return crate_root, root_toml, ws_pkg

    for m in root_toml.get("workspace", {}).get("members", []):
        m_dir = crate_root / m
        m_toml_path = m_dir / "Cargo.toml"
        if not m_toml_path.is_file():
            continue
        m_toml = tomllib.loads(m_toml_path.read_text(encoding="utf-8"))
        if m_toml.get("package", {}).get("name") == pkg_name:
            return m_dir, m_toml, ws_pkg
    raise SystemExit(f"workspace {root_toml_path} has no member with package.name={pkg_name!r}")

def declared_cargo_bins(crate_dir: pathlib.Path, cargo_toml: dict) -> set[str]:
    names = set()
    for b in cargo_toml.get("bin", []):
        if b.get("name"):
            names.add(b["name"])
    pkg_name = cargo_toml.get("package", {}).get("name")
    if (crate_dir / "src/main.rs").is_file() and pkg_name:
        names.add(pkg_name)
    bin_dir = crate_dir / "src/bin"
    if bin_dir.is_dir():
        for p in bin_dir.iterdir():
            if p.is_file() and p.suffix == ".rs":
                names.add(p.stem)
            elif p.is_dir() and (p / "main.rs").is_file():
                names.add(p.name)
    return names

def resolve_field(pkg_val, ws_val):
    if isinstance(pkg_val, dict) and pkg_val.get("workspace"):
        return ws_val
    return pkg_val if pkg_val is not None else ws_val

# Verify primary crate Cargo.toml + package + bins/lib + license.
primary_dir, primary_toml, primary_ws = resolve_crate(app_dir, rec["build"].get("package"))
primary_avail_bins = declared_cargo_bins(primary_dir, primary_toml)
for b in rec["build"].get("bins", []):
    if b not in primary_avail_bins:
        raise SystemExit(f"primary bin {b!r} not found in {primary_dir} (available={sorted(primary_avail_bins)})")

if rec["build"].get("lib", False):
    lib_tbl = primary_toml.get("lib")
    if lib_tbl is None and not (primary_dir / "src/lib.rs").is_file():
        raise SystemExit(f"lib=true recipe but {primary_dir} has no [lib] or src/lib.rs")
    lib_name = (lib_tbl or {}).get("name") or primary_toml["package"]["name"].replace("-", "_")
    crate_types = set((lib_tbl or {}).get("crate-type", []))
    out_libs = rec.get("output", {}).get("libs", [])
    out_static = rec.get("output", {}).get("static_libs", [])
    if not out_libs and not out_static:
        raise SystemExit("lib=true recipe must declare output.libs or output.static_libs")
    for so in out_libs:
        if "cdylib" not in crate_types:
            raise SystemExit(f"output.libs {so!r} requires cdylib in {primary_dir}/Cargo.toml (crate-type={sorted(crate_types)})")
        if so != f"lib{lib_name}.so":
            raise SystemExit(f"output.libs {so!r} != expected lib{lib_name}.so")
    for a in out_static:
        if "staticlib" not in crate_types:
            raise SystemExit(f"output.static_libs {a!r} requires staticlib in {primary_dir}/Cargo.toml (crate-type={sorted(crate_types)})")
        if a != f"lib{lib_name}.a":
            raise SystemExit(f"output.static_libs {a!r} != expected lib{lib_name}.a")

cargo_lic = resolve_field(primary_toml.get("package", {}).get("license"), primary_ws.get("license"))
if rec["package"]["license"] != cargo_lic:
    raise SystemExit(f"license mismatch: recipe={rec['package']['license']!r} Cargo.toml={cargo_lic!r}")

# Verify every [[build.extra_crates]] entry against its Cargo.toml + bins.
all_recipe_bins = list(rec["build"].get("bins", []))
for ec in rec["build"].get("extra_crates", []):
    ec_root = repo / ec["subdir"]
    ec_dir, ec_toml, _ec_ws = resolve_crate(ec_root, ec.get("package"))
    ec_avail_bins = declared_cargo_bins(ec_dir, ec_toml)
    for b in ec["bins"]:
        if b not in ec_avail_bins:
            raise SystemExit(f"extra_crates bin {b!r} not found in {ec_dir} (available={sorted(ec_avail_bins)})")
        all_recipe_bins.append(b)

if kind == "system":
    if rec["build"].get("manifest", ""):
        raise SystemExit("system recipe must omit [build].manifest")
    cargo_ver = resolve_field(primary_toml.get("package", {}).get("version"), primary_ws.get("version"))
    if rec["package"]["version"] != cargo_ver:
        raise SystemExit(f"version mismatch: recipe={rec['package']['version']!r} Cargo.toml={cargo_ver!r}")
else:
    manifest_rel = rec["build"].get("manifest", "")
    if not manifest_rel:
        raise SystemExit("app recipe missing [build].manifest")
    atrium_path = app_dir / manifest_rel
    if not atrium_path.is_file():
        raise SystemExit(f"missing {atrium_path}")
    atrium = tomllib.loads(atrium_path.read_text(encoding="utf-8"))
    app = atrium.get("app", {})
    if rec["package"]["id"] != app.get("id"):
        raise SystemExit(f"id mismatch: recipe={rec['package']['id']!r} {manifest_rel}={app.get('id')!r}")
    if rec["package"]["version"] != app.get("version"):
        raise SystemExit(f"version mismatch: recipe={rec['package']['version']!r} {manifest_rel}={app.get('version')!r}")

    expected_bins = []
    entry = app.get("entry")
    if not entry:
        raise SystemExit(f"{manifest_rel} missing [app].entry")
    expected_bins.append(entry.rsplit("/", 1)[-1])
    for worker in atrium.get("workers", []):
        w_entry = worker.get("entry")
        if not w_entry:
            raise SystemExit(f"{manifest_rel} [[workers]] entry missing")
        expected_bins.append(w_entry.rsplit("/", 1)[-1])
    roles = atrium.get("roles", {})
    if isinstance(roles, dict):
        for role in ("pinned", "app-settings"):
            sec = roles.get(role)
            if isinstance(sec, dict) and sec.get("entry"):
                expected_bins.append(sec["entry"].rsplit("/", 1)[-1])
    for c in app.get("commands", []):
        expected_bins.append(c.rsplit("/", 1)[-1])

    if all_recipe_bins != expected_bins:
        raise SystemExit(f"bins mismatch: recipe={all_recipe_bins!r} {manifest_rel}={expected_bins!r}")
PYEOF
    then
        ok "repo metadata + Cargo.toml/atrium.toml parity matches: $rel"
    else
        bad "metadata mismatch: $rel ($(cat "$WORK/meta.err"))"
    fi
done < "$WORK/first_party.list"

echo "=== 5. Validating all declarative recipe sets (check-set + parity)"
while IFS= read -r set_file; do
    rel=${set_file#"$REPO/"}
    if "$FABRICA" check-set "$set_file" --enforce-license >"$WORK/set.out" 2>&1; then
        ok "check-set --enforce-license: $rel"
    else
        bad "check-set --enforce-license: $rel ($(tr '\n' ' ' < "$WORK/set.out"))"
    fi
done < "$WORK/sets.list"

if python3 - "$REPO" <<'PYEOF' >"$WORK/set-part.err" 2>&1
import pathlib, sys, tomllib

repo = pathlib.Path(sys.argv[1])
discovered = sorted(p.relative_to(repo).as_posix() for p in repo.glob("recipes/org.atrium.*/recipe.toml"))
all_set = sorted(tomllib.loads((repo / "recipes/sets/all.toml").read_text())["set"]["recipes"])
sys_set = sorted(tomllib.loads((repo / "recipes/sets/system-services.toml").read_text())["set"]["recipes"])
app_set = sorted(tomllib.loads((repo / "recipes/sets/desktop-apps.toml").read_text())["set"]["recipes"])

if all_set != discovered:
    raise SystemExit(f"all.toml != discovered recipes (missing={set(discovered)-set(all_set)}, extra={set(all_set)-set(discovered)})")
if set(sys_set) & set(app_set):
    raise SystemExit(f"overlap between system-services and desktop-apps: {set(sys_set) & set(app_set)}")
if sorted(sys_set + app_set) != all_set:
    raise SystemExit("system-services.toml U desktop-apps.toml != all.toml")

for r in sys_set:
    k = tomllib.loads((repo / r).read_text())["package"]["kind"]
    if k != "system":
        raise SystemExit(f"non-system recipe {r} in system-services.toml")
for r in app_set:
    k = tomllib.loads((repo / r).read_text())["package"]["kind"]
    if k != "app":
        raise SystemExit(f"non-app recipe {r} in desktop-apps.toml")
PYEOF
then
    ok "recipes/sets/{all,system-services,desktop-apps}.toml cleanly partition all first-party recipes"
else
    bad "recipe set partition mismatch ($(cat "$WORK/set-part.err"))"
fi

if python3 - "$REPO" <<'PYEOF' >"$WORK/set-bs.err" 2>&1
import pathlib, re, sys, tomllib

repo = pathlib.Path(sys.argv[1])
bs = tomllib.loads((repo / "recipes/sets/bootstrap-userspace.toml").read_text())["set"]["recipes"]
seen = {}
for rel in bs:
    rec = tomllib.loads((repo / rel).read_text())
    pid = rec["package"]["id"]
    bins = list(rec["build"]["bins"])
    for ec in rec["build"].get("extra_crates", []):
        bins.extend(ec["bins"])
    for b in bins:
        if b in seen:
            raise SystemExit(f"binary collision in bootstrap-userspace.toml: {b} ({seen[b]} vs {pid})")
        seen[b] = pid

boot_sh = (repo / "scripts/bootstrap-atrium.sh").read_text(encoding="utf-8")
m = re.search(r'^BOOTSTRAP_USERSPACE_BINS="([^"]+)"', boot_sh, re.MULTILINE)
if not m:
    raise SystemExit("scripts/bootstrap-atrium.sh missing BOOTSTRAP_USERSPACE_BINS")
sh_bins = set(m.group(1).split())
if set(seen.keys()) != sh_bins:
    raise SystemExit(f"bootstrap-atrium.sh bins mismatch: only_in_set={sorted(set(seen)-sh_bins)} only_in_sh={sorted(sh_bins-set(seen))}")
PYEOF
then
    ok "bootstrap-userspace.toml has 0 bin collisions and exact parity with scripts/bootstrap-atrium.sh"
else
    bad "bootstrap-userspace.toml / bootstrap-atrium.sh parity failed ($(cat "$WORK/set-bs.err"))"
fi

echo "=== 6. Live repro-check and build execution on hello-cmake and hello-meson"
for spec in \
    "hello-cmake:hello-cmake:libhellohelper.so" \
    "hello-meson:hello-meson:libhellomeson.so"
do
    ex_name=${spec%%:*}
    rest=${spec#*:}
    ex_bin=${rest%%:*}
    ex_lib=${rest#*:}
    ex_dir="$REPO/recipes/examples/$ex_name"
    ex_recipe="$ex_dir/recipe.toml"

    if "$FABRICA" repro-check "$ex_recipe" \
        --source-dir "$ex_dir/src" \
        --manifest-dir "$ex_dir" \
        --enforce-license >"$WORK/repro-$ex_name.out" 2>&1; then
        ok "repro-check passed: $ex_name"
    else
        bad "repro-check failed: $ex_name ($(tr '\n' ' ' < "$WORK/repro-$ex_name.out"))"
    fi

    out_dir="$WORK/build-$ex_name"
    if "$FABRICA" build "$ex_recipe" \
        --source-dir "$ex_dir/src" \
        --manifest-dir "$ex_dir" \
        --out "$out_dir" \
        --enforce-license >"$WORK/build-$ex_name.out" 2>&1; then
        ok "build passed: $ex_name"
    else
        bad "build failed: $ex_name ($(tr '\n' ' ' < "$WORK/build-$ex_name.out"))"
    fi

    want_out="${ex_bin}[atrium]:/src/main.c:42"
    if [ -x "$out_dir/bin/$ex_bin" ]; then
        got_out=$("$out_dir/bin/$ex_bin" 2>"$WORK/run-$ex_name.err" || true)
        check "$ex_name executes with /src/main.c prefix-map and private \$ORIGIN/../lib" "$want_out" "$got_out"
    else
        bad "$ex_name missing executable $out_dir/bin/$ex_bin"
    fi

    if [ -s "$out_dir/components.index" ] \
        && [ -s "$out_dir/lib/$ex_lib" ] \
        && grep -q "bin/$ex_bin" "$out_dir/components.index" \
        && grep -q "lib/$ex_lib" "$out_dir/components.index"; then
        ok "$ex_name components.index and lib/$ex_lib verified"
    else
        bad "$ex_name missing components.index or lib/$ex_lib entries"
    fi
done

echo "=== 7. Two-build fabrica -> opifex sign --expect -> archive -> publish.sh pipeline"
PIPE="$WORK/pipeline"
KEYS="$PIPE/keys"
BLOBS="$PIPE/blobs"
CAT_DIR="$PIPE/catalog-repo"
BUILD1="$PIPE/b1/out"
BUILD2="$PIPE/second_build_longer_path/out"
mkdir -p "$KEYS" "$BLOBS" "$CAT_DIR/incoming" "$PIPE/b1" "$PIPE/second_build_longer_path"

# Generate disposable P-256 keys (root1..3, catalog, platform).
(
    umask 077
    for k in root1 root2 root3 catalog platform; do
        openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$KEYS/$k.pem" >/dev/null 2>&1
    done
)

# Initialize test catalog root with platform scope covering org.atrium. and org.example.
"$OPIFEX" catalog root-new "$CAT_DIR/site" \
    --name "Fabrica Pipeline Test" \
    --root "$KEYS/root1.pem" \
    --root "$KEYS/root2.pem" \
    --root "$KEYS/root3.pem" \
    --catalog "$KEYS/catalog.pem" \
    --platform "$KEYS/platform.pem" >/dev/null

python3 - "$CAT_DIR/site/root.toml" <<'PYEOF'
import pathlib
import sys

p = pathlib.Path(sys.argv[1])
text = p.read_text(encoding="utf-8")
old = 'prefixes = ["org.atrium."]'
new = 'prefixes = ["org.atrium.", "org.example."]'
if old not in text:
    raise SystemExit("expected platform prefixes line in root.toml")
p.write_text(text.replace(old, new, 1), encoding="utf-8")
PYEOF

"$OPIFEX" catalog root-sign "$CAT_DIR/site" --key "$KEYS/root1.pem" >/dev/null
"$OPIFEX" catalog root-sign "$CAT_DIR/site" --key "$KEYS/root2.pem" >/dev/null
ROOT_SHA=$(file_sha256 "$CAT_DIR/site/root.toml")

# 7.1 Independent two-directory builds of hello-cmake.
HELLO_CMAKE_DIR="$REPO/recipes/examples/hello-cmake"
HELLO_CMAKE_RECIPE="$HELLO_CMAKE_DIR/recipe.toml"
"$FABRICA" build "$HELLO_CMAKE_RECIPE" \
    --source-dir "$HELLO_CMAKE_DIR/src" \
    --manifest-dir "$HELLO_CMAKE_DIR" \
    --out "$BUILD1" \
    --enforce-license >"$PIPE/b1.log" 2>&1
"$FABRICA" build "$HELLO_CMAKE_RECIPE" \
    --source-dir "$HELLO_CMAKE_DIR/src" \
    --manifest-dir "$HELLO_CMAKE_DIR" \
    --out "$BUILD2" \
    --enforce-license >"$PIPE/b2.log" 2>&1

"$OPIFEX" sign --list "$BUILD1" > "$PIPE/list1"
"$OPIFEX" sign --list "$BUILD2" > "$PIPE/list2"
list1=$(cat "$PIPE/list1")
list2=$(cat "$PIPE/list2")
if [ -n "$list1" ] && [ "$list1" = "$list2" ]; then
    ok "two independent fabrica builds produce identical opifex sign --list tuples"
else
    bad "two-build list mismatch: list1=[$list1] list2=[$list2]"
fi

# 7.2 Offline signing with --expect list2.
if "$OPIFEX" sign "$BUILD1" --key "$KEYS/platform.pem" --expect "$PIPE/list2" >"$PIPE/sign.log" 2>&1 \
    && [ -s "$BUILD1/atrium.toml.sig" ]; then
    ok "offline opifex sign --expect list2 succeeded"
else
    bad "offline opifex sign --expect failed ($(tr '\n' ' ' < "$PIPE/sign.log"))"
fi

# 7.3 Archive to .insula and generate git-pinned SourceProvenance TOML.
ARCHIVE_NAME="hello-cmake-0.1.0-aarch64.insula"
ARCHIVE_PATH="$BLOBS/$ARCHIVE_NAME"
HEAD_COMMIT=$(git -C "$REPO" rev-parse HEAD)
HEAD_EPOCH=$(git -C "$REPO" show -s --format=%ct HEAD)
CMAKE_LOCK_SHA=$(file_sha256 "$HELLO_CMAKE_DIR/src/CMakeLists.txt")
SRC_PROV="$CAT_DIR/incoming/hello-cmake.source.toml"

cat > "$SRC_PROV" <<EOF
url = "https://github.com/atrium-os/atrium.git"
commit = "$HEAD_COMMIT"
lock_sha256 = "$CMAKE_LOCK_SHA"
toolchains = ["c-dev@2026.11"]
build_kind = "cmake"
subdir = "recipes/examples/hello-cmake/src"
source_date_epoch = $HEAD_EPOCH
EOF

if "$OPIFEX" archive "$BUILD1" "$ARCHIVE_PATH" >"$PIPE/archive.log" 2>&1 \
    && [ -s "$ARCHIVE_PATH" ] \
    && [ "$(file_size "$SRC_PROV")" -le 8192 ]; then
    ok "opifex archive and git-pinned SourceProvenance TOML created"
else
    bad "opifex archive or provenance generation failed"
fi
ARCHIVE_SHA=$(file_sha256 "$ARCHIVE_PATH")

# 7.4 Start ephemeral local HTTPS server with self-signed SAN cert.
(
    umask 077
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -nodes -keyout "$PIPE/tls.key" -out "$PIPE/tls.crt" \
        -days 1 -subj "/CN=127.0.0.1" \
        -addext "subjectAltName=IP:127.0.0.1,DNS:localhost" >/dev/null 2>&1
)

python3 - "$BLOBS" "$PIPE/tls.crt" "$PIPE/tls.key" "$PIPE/https.port" <<'PYEOF' >"$PIPE/https.log" 2>&1 &
import functools
import http.server
import os
import ssl
import sys

serve_dir, cert_path, key_path, port_file = sys.argv[1:5]

class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

handler = functools.partial(QuietHandler, directory=serve_dir)
httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(certfile=cert_path, keyfile=key_path)
httpd.socket = ctx.wrap_socket(httpd.socket, server_side=True)

tmp_port = port_file + ".tmp"
with open(tmp_port, "w", encoding="utf-8") as f:
    f.write(f"{httpd.server_address[1]}\n")
os.replace(tmp_port, port_file)

httpd.serve_forever()
PYEOF
HTTPS_PID=$!

waited=0
while [ ! -s "$PIPE/https.port" ] && [ "$waited" -lt 50 ]; do
    if ! kill -0 "$HTTPS_PID" 2>/dev/null; then
        cat "$PIPE/https.log" >&2
        gate_abort "ephemeral HTTPS server exited prematurely"
    fi
    sleep 0.1
    waited=$((waited + 1))
done
[ -s "$PIPE/https.port" ] || gate_abort "timed out waiting for ephemeral HTTPS server"
HTTPS_PORT=$(tr -d '[:space:]' < "$PIPE/https.port")
ARCHIVE_URL="https://127.0.0.1:$HTTPS_PORT/$ARCHIVE_NAME"

CURL_CA_BUNDLE="$PIPE/tls.crt"
export CURL_CA_BUNDLE

if curl -fsSL --proto '=https' --proto-redir '=https' -o "$PIPE/probe.insula" "$ARCHIVE_URL" \
    && [ "$(file_sha256 "$PIPE/probe.insula")" = "$ARCHIVE_SHA" ]; then
    ok "ephemeral HTTPS server serves .insula over verified TLS (127.0.0.1:$HTTPS_PORT)"
else
    bad "ephemeral HTTPS server TLS probe failed"
fi

REQ_TOML="$CAT_DIR/incoming/hello-cmake.toml"
cat > "$REQ_TOML" <<EOF
archive = "$ARCHIVE_URL"
sha256  = "$ARCHIVE_SHA"
arch    = "aarch64"
EOF

# 7.5 publish.sh check with REQUIRE_SOURCE=1 + sibling .source.toml + EXPECT_LIST=list2 PASSES.
if (cd "$CAT_DIR" && OPIFEX="$OPIFEX" ATRIUM_ROOT_SHA256="$ROOT_SHA" \
    REQUIRE_SOURCE=1 EXPECT_LIST="$PIPE/list2" sh "$PUBLISH_SH" check) >"$PIPE/pub-check-ok.log" 2>&1 \
    && [ -f "$REQ_TOML" ] && [ -f "$SRC_PROV" ] && [ ! -d "$CAT_DIR/site/entries" ]; then
    ok "publish.sh check passes with REQUIRE_SOURCE=1 + sibling .source.toml + EXPECT_LIST"
else
    bad "publish.sh check failed unexpectedly ($(tr '\n' ' ' < "$PIPE/pub-check-ok.log"))"
fi

# 7.6 publish.sh check with 1-byte tampered EXPECT_LIST FAILS.
python3 - "$PIPE/list2" "$PIPE/list2-tampered" <<'PYEOF'
import pathlib
import sys

line = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8").strip()
parts = line.split()
if len(parts) != 4 or not parts[2].startswith("sha256:"):
    raise SystemExit(f"unexpected list2 format: {line!r}")
digest = parts[2][len("sha256:"):]
flipped = ("1" if digest[-1] == "0" else "0")
parts[2] = "sha256:" + digest[:-1] + flipped
pathlib.Path(sys.argv[2]).write_text(" ".join(parts) + "\n", encoding="utf-8")
PYEOF

if (cd "$CAT_DIR" && OPIFEX="$OPIFEX" ATRIUM_ROOT_SHA256="$ROOT_SHA" \
    REQUIRE_SOURCE=1 EXPECT_LIST="$PIPE/list2-tampered" sh "$PUBLISH_SH" check) >"$PIPE/pub-check-tamper.log" 2>&1; then
    bad "publish.sh check accepted 1-byte tampered EXPECT_LIST"
elif grep -q 'EXPECT_LIST mismatch' "$PIPE/pub-check-tamper.log"; then
    ok "publish.sh check rejects 1-byte tampered EXPECT_LIST"
else
    bad "publish.sh check failed for wrong reason on tampered EXPECT_LIST ($(tr '\n' ' ' < "$PIPE/pub-check-tamper.log"))"
fi

# 7.7 publish.sh check with missing .source.toml under default REQUIRE_SOURCE=1 FAILS.
mv "$SRC_PROV" "$PIPE/hello-cmake.source.toml.bak"
if (cd "$CAT_DIR" && env -u REQUIRE_SOURCE OPIFEX="$OPIFEX" ATRIUM_ROOT_SHA256="$ROOT_SHA" \
    EXPECT_LIST="$PIPE/list2" sh "$PUBLISH_SH" check) >"$PIPE/pub-check-nosrc.log" 2>&1; then
    mv "$PIPE/hello-cmake.source.toml.bak" "$SRC_PROV"
    bad "publish.sh check accepted missing .source.toml under default REQUIRE_SOURCE=1"
elif grep -q 'missing source provenance' "$PIPE/pub-check-nosrc.log"; then
    mv "$PIPE/hello-cmake.source.toml.bak" "$SRC_PROV"
    ok "publish.sh check rejects missing .source.toml under default REQUIRE_SOURCE=1"
else
    mv "$PIPE/hello-cmake.source.toml.bak" "$SRC_PROV"
    bad "publish.sh check failed for wrong reason on missing .source.toml ($(tr '\n' ' ' < "$PIPE/pub-check-nosrc.log"))"
fi

# 7.8 publish.sh publish succeeds.
if (cd "$CAT_DIR" && OPIFEX="$OPIFEX" ATRIUM_ROOT_SHA256="$ROOT_SHA" \
    CATALOG_KEY="$KEYS/catalog.pem" REQUIRE_SOURCE=1 EXPECT_LIST="$PIPE/list2" \
    sh "$PUBLISH_SH" publish) >"$PIPE/pub-run.log" 2>&1; then
    ok "publish.sh publish succeeded"
else
    bad "publish.sh publish failed ($(tr '\n' ' ' < "$PIPE/pub-run.log"))"
fi

# 7.9 Verify publish.sh appended entry, signed head, and moved incoming -> done.
if [ -s "$CAT_DIR/site/head" ] \
    && [ -s "$CAT_DIR/site/head.sig" ] \
    && [ -s "$CAT_DIR/site/entries/000000.p1" ] \
    && [ ! -e "$REQ_TOML" ] \
    && [ ! -e "$SRC_PROV" ] \
    && [ -f "$CAT_DIR/done/hello-cmake.toml" ] \
    && [ -f "$CAT_DIR/done/hello-cmake.source.toml" ]; then
    ok "publish.sh appended log entry, signed site/head, and moved incoming files to done/"
else
    bad "publish.sh post-publish layout check failed"
fi

# 7.10 Verify published catalog root + full Merkle log sync via opifex catalog.
CLIENT_STATE="$PIPE/client-state"
if "$OPIFEX" catalog verify-root "$CAT_DIR/site" --sha256 "$ROOT_SHA" >"$PIPE/verify-root.log" 2>&1 \
    && "$OPIFEX" catalog sync "$CLIENT_STATE" --from "$CAT_DIR/site" --root "$CAT_DIR/site/root.toml" >"$PIPE/sync.log" 2>&1; then
    ok "opifex catalog verify-root and catalog sync verified published site"
else
    bad "catalog verification/sync failed ($(tr '\n' ' ' < "$PIPE/verify-root.log") $(tr '\n' ' ' < "$PIPE/sync.log"))"
fi

# 7.11 Verify synced catalog release + verified SourceProvenance fields.
if "$OPIFEX" catalog list "$CLIENT_STATE" >"$PIPE/cat-list.out" 2>&1 \
    && grep -Eq 'org\.example\.hello-cmake +app +0\.1\.0 \(aarch64\)' "$PIPE/cat-list.out" \
    && python3 - "$CLIENT_STATE/catalog.toml" "$HEAD_COMMIT" "$CMAKE_LOCK_SHA" "$HEAD_EPOCH" <<'PYEOF' >"$PIPE/cat-prov.err" 2>&1
import pathlib
import sys
import tomllib

local_path, want_commit, want_lock, want_epoch = sys.argv[1:5]
data = tomllib.loads(pathlib.Path(local_path).read_text(encoding="utf-8"))
releases = data.get("release", [])
matches = [r for r in releases if r.get("id") == "org.example.hello-cmake" and r.get("version") == "0.1.0"]
if len(matches) != 1:
    raise SystemExit(f"expected 1 org.example.hello-cmake release, got {len(matches)}")
src = matches[0].get("source")
if not isinstance(src, dict):
    raise SystemExit("release is missing verified source provenance")
if src.get("url") != "https://github.com/atrium-os/atrium.git":
    raise SystemExit(f"unexpected source.url: {src.get('url')!r}")
if src.get("commit") != want_commit:
    raise SystemExit(f"unexpected source.commit: {src.get('commit')!r}")
if src.get("lock_sha256") != want_lock:
    raise SystemExit(f"unexpected source.lock_sha256: {src.get('lock_sha256')!r}")
if src.get("build_kind") != "cmake":
    raise SystemExit(f"unexpected source.build_kind: {src.get('build_kind')!r}")
if src.get("subdir") != "recipes/examples/hello-cmake/src":
    raise SystemExit(f"unexpected source.subdir: {src.get('subdir')!r}")
if src.get("toolchains") != ["c-dev@2026.11"]:
    raise SystemExit(f"unexpected source.toolchains: {src.get('toolchains')!r}")
if src.get("source_date_epoch") != int(want_epoch):
    raise SystemExit(f"unexpected source.source_date_epoch: {src.get('source_date_epoch')!r}")
PYEOF
then
    ok "synced catalog carries org.example.hello-cmake with verified SourceProvenance"
else
    bad "synced catalog provenance verification failed ($(cat "$PIPE/cat-prov.err" 2>/dev/null || true))"
fi

gate_end
