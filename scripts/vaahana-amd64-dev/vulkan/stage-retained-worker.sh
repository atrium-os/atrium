#!/bin/sh
# Run on the disposable FreeBSD guest with the updated Portcullis CLI.
# The caller supplies a verified native Vulkan kit and signs the staged tree.
set -eu
test "$#" -eq 3 || { echo "usage: $0 FRESCO_3D_RENDERER NATIVE_VULKAN_KIT NEW_BUNDLE_TREE" >&2; exit 2; }
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
worker=$1 kit=$2 tree=$3
test -x "$worker"
mkdir -m 0755 "$tree"
# install -d applies its mode to the named directories. Specify the parents
# too so a private operator umask cannot hide the ICD or broker from the UID.
install -d -m 0755 "$tree/usr" "$tree/usr/share" "$tree/usr/share/vulkan" \
    "$tree/atrium" "$tree/atrium/sockets"
install -d -m 0755 "$tree/bin" "$tree/lib" "$tree/usr/share/vulkan/icd.d" \
    "$tree/atrium/sockets/aqueduct-gpu" "$tree/tmp"
install -m 0555 "$worker" "$tree/bin/fresco-3d-renderer"
# The gate's trusted reader runs in the worker jail under the worker UID.
install -m 0555 /bin/cat "$tree/bin/cat"
install -m 0444 "$kit/lib/libvulkan.so.1" "$kit/lib/libatrium_vk_icd.so" "$tree/lib/"
install -m 0444 "$kit/atrium_icd.json" "$tree/usr/share/vulkan/icd.d/"
install -m 0444 "$kit/LICENSE-Vulkan-Loader" "$tree/"
install -m 0444 "$here/retained-worker.toml" "$tree/atrium.toml"
portcullis launch --dry-run "$tree"
