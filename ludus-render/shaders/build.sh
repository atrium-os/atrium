#!/bin/sh
# Compile the renderer's GLSL to SPIR-V beside the sources. The .spv files are
# build outputs (gitignored), like every bundle's. GLSLANG names the compiler.
set -eu
cd "$(dirname "$0")"
glslang=${GLSLANG:-glslangValidator}
for src in *.vert *.frag; do
    "$glslang" --quiet -V --target-env vulkan1.0 -o "$src.spv" "$src"
    # A particle's stages and the show pass's have one form each.
    case $src in particle.* | show.*) continue ;; esac
    # The same stage for a batch: each instance placed by its row.
    "$glslang" --quiet -V --target-env vulkan1.0 -DROWS -o "${src%.*}.rows.${src##*.}.spv" "$src"
    # The scene's fragment stage for a material with a finish, alone and
    # for a batch.
    case $src in scene.frag)
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -o scene.finish.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DROWS -o scene.finish.rows.frag.spv "$src"
        # And for a finish that names no texture, which reads none.
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DBARE -o scene.finish.bare.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DBARE -DROWS -o scene.finish.bare.rows.frag.spv "$src" ;;
    esac
    # The same vertex stage for a skinned mesh: each vertex moved by its joints.
    case $src in *.vert)
        "$glslang" --quiet -V --target-env vulkan1.0 -DSKIN -o "${src%.*}.skin.vert.spv" "$src" ;;
    esac
done
# A game's own surface stage, for the tests: the scene's fragment stage with
# the cooker's toon ramp after it, as the cooker builds a title's.
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cat scene.frag ../../ludus-cook/fixtures/toon.surface.glsl >"$stage/toon.frag"
"$glslang" --quiet -V --target-env vulkan1.0 -DSURFACE -o toon.surface.spv "$stage/toon.frag"
