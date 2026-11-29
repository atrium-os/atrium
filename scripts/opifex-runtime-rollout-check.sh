#!/bin/sh
# Rehearse the first grant and release with disposable keys, offline.
# Inputs are unsigned packed trees. Only public rehearsal artifacts go to OUT.
set -eu
. "$(dirname "$0")/lib/gate.sh"
gate_begin opifex-runtime-rollout 8
[ "$#" = 4 ] || gate_abort "usage: $0 OPIFEX RUNTIME PLAYER OUT"
pair_check=$(dirname "$0")/opifex-check-opus-player.py
python3 "$pair_check" "$2" "$3" && ok "Player delegates the decoder dependency to the Opus release" || gate_abort "package pair"
op=$1
mkdir "$4"
out=$(cd "$4" && pwd)
keys=$(mktemp -d)
trap 'rm -rf "$keys"' EXIT
cp -R "$3" "$keys/no-delegation"
# Rename the one table so all worker bytes and declared entries stay identical.
sed 's/^\[\[shared-runtime\]\]$/[[removed-for-test]]/' "$3/atrium.toml" > "$keys/no-delegation/atrium.toml"
if python3 "$pair_check" "$2" "$keys/no-delegation" > "$keys/result" 2>&1; then
    bad "Player with no runtime delegation accepted"
elif grep -q 'Player must delegate Opus' "$keys/result"; then
    ok "missing Player delegation denied"
else
    gate_abort "missing-delegation control failed for another reason"
fi
for name in one two three platform catalog; do
    (umask 077; openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$keys/$name")
done
site=$out/site
"$op" catalog root-new "$site" --name "Opifex rehearsal" --root "$keys/one" --root "$keys/two" \
    --root "$keys/three" --catalog "$keys/catalog" --platform "$keys/platform"
cp "$site/root.toml" "$out/rehearsal-pin.toml"
pin=$(shasum -a 256 "$out/rehearsal-pin.toml" | cut -d' ' -f1)
for signer in one one; do "$op" catalog root-sign "$site" --key "$keys/$signer"; done
if "$op" catalog verify-root "$site" --sha256 "$pin"; then bad "one signer counted twice"; else ok "duplicate signature denied"; fi
"$op" catalog root-sign "$site" --key "$keys/two"
"$op" catalog verify-root "$site" --sha256 "$pin" && ok "threshold signed grant" || gate_abort "threshold verification"
if "$op" catalog verify-root "$site" --sha256 "0000000000000000000000000000000000000000000000000000000000000000"; then bad "wrong pin accepted"; else ok "wrong pin denied"; fi
cp -R "$2" "$out/runtime"
cp -R "$3" "$out/player"
"$op" sign "$out/runtime" "$out/player" --key "$keys/platform"
for pkg in runtime player; do "$op" archive "$out/$pkg" "$out/$pkg.insula"; done
# A platform key can publish the runtime only when the signed scope includes it.
mkdir "$out/app-only"
sed 's/, "runtime"//g' "$site/root.toml" > "$out/app-only/root.toml"
for signer in one two; do "$op" catalog root-sign "$out/app-only" --key "$keys/$signer"; done
add() {
    "$op" catalog add "$1" "$out/$2" --arch aarch64 --archive "$out/$2.insula" --url "https://rehearsal.invalid/$2.insula"
}
if add "$out/app-only" runtime; then bad "missing runtime grant accepted"; else ok "missing runtime grant denied"; fi
for pkg in runtime player; do add "$site" "$pkg"; done
"$op" catalog head "$site" --key "$keys/catalog"
"$op" catalog sync "$out/state" --from "$site" --root "$out/rehearsal-pin.toml"
"$op" catalog list "$out/state" > "$out/releases"
grep -Eq 'org\.atrium\.runtime\.opus +runtime +1\.6\.1 \(aarch64\)' "$out/releases" && ok "client sees Opus" || bad "Opus missing"
grep -Eq 'org\.atrium\.player +app +0\.1\.1 \(aarch64\)' "$out/releases" && ok "client sees Player" || bad "Player missing"
gate_end
