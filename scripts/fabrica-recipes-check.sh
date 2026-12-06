#!/bin/sh
# fabrica-recipes-check.sh: host CI validator for recipes/** and the two-build
# Fabrica -> Opifex -> catalog-repo/publish.sh release pipeline.
#
# Checks:
#   1. Builds `fabrica` and `opifex` once from `portcullis/Cargo.toml`.
#   2. Discovers every `recipes/**/recipe.toml` (failing if < 14 recipes or < 12
#      first-party `org.atrium.*` recipes are present) and validates each with
#      `fabrica check --enforce-license` and `fabrica jail-plan` (`vnet = new`,
#      `devfs_ruleset = 22`).
#   3. Verifies every first-party `recipes/org.atrium.*/recipe.toml` against:
#      - `fabrica provenance --enforce-license` (<= 8192 bytes),
#      - actual `<subdir>/Cargo.lock` SHA-256,
#      - `<subdir>/atrium.toml` (`[app].id`, `[app].version`, `[app].entry` +
#        `[[workers]].entry` + optional `[roles.app-settings].entry`) and
#        `<subdir>/Cargo.toml` permissive SPDX license.
#   4. Runs live two-directory `fabrica repro-check` and `fabrica build` on both
#      `recipes/examples/hello-cmake` and `recipes/examples/hello-meson`,
#      executing each built binary to confirm `-ffile-prefix-map` (`/src/main.c`)
#      and private `$ORIGIN/../lib` shared library loading plus `components.index`.
#   5. Runs a full two-build `fabrica` -> `opifex sign --expect` -> `opifex archive`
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
gate_begin fabrica-recipes 85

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
    if [ -x "$FABRICA" ] && [ -x "$OPIFEX" ]; then
        ok "built fabrica and opifex binaries"
    else
        gate_abort "cargo build succeeded but binaries missing under $TARGET_ROOT/debug"
    fi
else
    cat "$WORK/cargo-build.log" >&2
    gate_abort "cargo build failed for fabrica/opifex"
fi

echo "=== 2. Discovering recipes under recipes/"
find "$REPO/recipes" -name recipe.toml -type f | LC_ALL=C sort > "$WORK/all_recipes.list"
find "$REPO/recipes" -maxdepth 2 -path "$REPO/recipes/org.atrium.*/recipe.toml" -type f \
    | LC_ALL=C sort > "$WORK/first_party.list"

recipe_count=$(wc -l < "$WORK/all_recipes.list" | tr -d '[:space:]')
first_party_count=$(wc -l < "$WORK/first_party.list" | tr -d '[:space:]')

if [ "$recipe_count" -ge 14 ] && [ "$first_party_count" -ge 12 ]; then
    ok "discovered $recipe_count recipes ($first_party_count first-party, $((recipe_count - first_party_count)) examples)"
else
    gate_abort "expected >= 14 recipes (>= 12 first-party), found $recipe_count ($first_party_count first-party)"
fi

EXPECTED_CHECKS=$((2 + recipe_count * 2 + first_party_count * 3 + 8 + 11))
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

echo "=== 4. Verifying all first-party recipes against repo metadata and provenance"
while IFS= read -r recipe; do
    rel=${recipe#"$REPO/"}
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
lock_path = repo / subdir / "Cargo.lock"
if not lock_path.is_file():
    raise SystemExit(f"missing {lock_path}")
expected = rec["source"]["lock_sha256"]
actual = hashlib.sha256(lock_path.read_bytes()).hexdigest()
if actual != expected:
    raise SystemExit(f"{subdir}/Cargo.lock sha256 mismatch: recipe={expected} actual={actual}")
PYEOF
    then
        ok "Cargo.lock sha256 matches: $rel"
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
subdir = rec["source"]["subdir"]
app_dir = repo / subdir

atrium_path = app_dir / "atrium.toml"
if not atrium_path.is_file():
    raise SystemExit(f"missing {atrium_path}")
atrium = tomllib.loads(atrium_path.read_text(encoding="utf-8"))
app = atrium.get("app", {})

if rec["package"]["id"] != app.get("id"):
    raise SystemExit(f"id mismatch: recipe={rec['package']['id']!r} atrium.toml={app.get('id')!r}")
if rec["package"]["version"] != app.get("version"):
    raise SystemExit(f"version mismatch: recipe={rec['package']['version']!r} atrium.toml={app.get('version')!r}")

expected_bins = []
entry = app.get("entry")
if not entry:
    raise SystemExit("atrium.toml missing [app].entry")
expected_bins.append(entry.rsplit("/", 1)[-1])
for worker in atrium.get("workers", []):
    w_entry = worker.get("entry")
    if not w_entry:
        raise SystemExit("atrium.toml [[workers]] entry missing")
    expected_bins.append(w_entry.rsplit("/", 1)[-1])
roles = atrium.get("roles", {})
if isinstance(roles, dict):
    app_settings = roles.get("app-settings")
    if isinstance(app_settings, dict) and app_settings.get("entry"):
        expected_bins.append(app_settings["entry"].rsplit("/", 1)[-1])

if rec["build"]["bins"] != expected_bins:
    raise SystemExit(f"bins mismatch: recipe={rec['build']['bins']!r} atrium.toml={expected_bins!r}")

cargo_path = app_dir / "Cargo.toml"
if not cargo_path.is_file():
    raise SystemExit(f"missing {cargo_path}")
cargo = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
cargo_lic = cargo.get("package", {}).get("license") or cargo.get("workspace", {}).get("package", {}).get("license")
if rec["package"]["license"] != cargo_lic:
    raise SystemExit(f"license mismatch: recipe={rec['package']['license']!r} Cargo.toml={cargo_lic!r}")
PYEOF
    then
        ok "atrium.toml + Cargo.toml metadata matches: $rel"
    else
        bad "metadata mismatch: $rel ($(cat "$WORK/meta.err"))"
    fi
done < "$WORK/first_party.list"

echo "=== 5. Live repro-check and build execution on hello-cmake and hello-meson"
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

echo "=== 6. Two-build fabrica -> opifex sign --expect -> archive -> publish.sh pipeline"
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

# 6.1 Independent two-directory builds of hello-cmake.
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

# 6.2 Offline signing with --expect list2.
if "$OPIFEX" sign "$BUILD1" --key "$KEYS/platform.pem" --expect "$PIPE/list2" >"$PIPE/sign.log" 2>&1 \
    && [ -s "$BUILD1/atrium.toml.sig" ]; then
    ok "offline opifex sign --expect list2 succeeded"
else
    bad "offline opifex sign --expect failed ($(tr '\n' ' ' < "$PIPE/sign.log"))"
fi

# 6.3 Archive to .insula and generate git-pinned SourceProvenance TOML.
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

# 6.4 Start ephemeral local HTTPS server with self-signed SAN cert.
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

# 6.5 publish.sh check with REQUIRE_SOURCE=1 + sibling .source.toml + EXPECT_LIST=list2 PASSES.
if (cd "$CAT_DIR" && OPIFEX="$OPIFEX" ATRIUM_ROOT_SHA256="$ROOT_SHA" \
    REQUIRE_SOURCE=1 EXPECT_LIST="$PIPE/list2" sh "$PUBLISH_SH" check) >"$PIPE/pub-check-ok.log" 2>&1 \
    && [ -f "$REQ_TOML" ] && [ -f "$SRC_PROV" ] && [ ! -d "$CAT_DIR/site/entries" ]; then
    ok "publish.sh check passes with REQUIRE_SOURCE=1 + sibling .source.toml + EXPECT_LIST"
else
    bad "publish.sh check failed unexpectedly ($(tr '\n' ' ' < "$PIPE/pub-check-ok.log"))"
fi

# 6.6 publish.sh check with 1-byte tampered EXPECT_LIST FAILS.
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

# 6.7 publish.sh check with missing .source.toml under default REQUIRE_SOURCE=1 FAILS.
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

# 6.8 publish.sh publish succeeds.
if (cd "$CAT_DIR" && OPIFEX="$OPIFEX" ATRIUM_ROOT_SHA256="$ROOT_SHA" \
    CATALOG_KEY="$KEYS/catalog.pem" REQUIRE_SOURCE=1 EXPECT_LIST="$PIPE/list2" \
    sh "$PUBLISH_SH" publish) >"$PIPE/pub-run.log" 2>&1; then
    ok "publish.sh publish succeeded"
else
    bad "publish.sh publish failed ($(tr '\n' ' ' < "$PIPE/pub-run.log"))"
fi

# 6.9 Verify publish.sh appended entry, signed head, and moved incoming -> done.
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

# 6.10 Verify published catalog root + full Merkle log sync via opifex catalog.
CLIENT_STATE="$PIPE/client-state"
if "$OPIFEX" catalog verify-root "$CAT_DIR/site" --sha256 "$ROOT_SHA" >"$PIPE/verify-root.log" 2>&1 \
    && "$OPIFEX" catalog sync "$CLIENT_STATE" --from "$CAT_DIR/site" --root "$CAT_DIR/site/root.toml" >"$PIPE/sync.log" 2>&1; then
    ok "opifex catalog verify-root and catalog sync verified published site"
else
    bad "catalog verification/sync failed ($(tr '\n' ' ' < "$PIPE/verify-root.log") $(tr '\n' ' ' < "$PIPE/sync.log"))"
fi

# 6.11 Verify synced catalog release + verified SourceProvenance fields.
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
