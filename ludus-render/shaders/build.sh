#!/bin/sh
# Compile the renderer's GLSL to SPIR-V beside the sources. The .spv files are
# build outputs (gitignored), like every bundle's. GLSLANG names the compiler.
set -eu
cd "$(dirname "$0")"
glslang=${GLSLANG:-glslangValidator}
# PROBE=1 also builds, in probe/1 to probe/7, the scene's fragment stages
# with one part left out of each, for a measurement (`Renderer::probe`).
# Any other build leaves no such directory.
rm -rf probe
for src in *.vert *.frag; do
    case $src in vis.*) continue ;; esac
    "$glslang" --quiet -V --target-env vulkan1.0 -o "$src.spv" "$src"
    # A particle's stages, the show pass's, a cut-out's shadow and depth pre-pass
    # have one form each.
    case $src in particle.* | show.* | cut.* | depth.*) continue ;; esac
    # The same stage for a batch: each instance placed by its row.
    "$glslang" --quiet -V --target-env vulkan1.0 -DROWS -o "${src%.*}.rows.${src##*.}.spv" "$src"
    # The scene's fragment stage for a material with a finish, alone and
    # for a batch.
    case $src in scene.frag)
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -o scene.finish.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DROWS -o scene.finish.rows.frag.spv "$src"
        # And for a finish that names no texture, which reads none.
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DBARE -o scene.finish.bare.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DBARE -DROWS -o scene.finish.bare.rows.frag.spv "$src"
        # For a cut-out finish, which leaves out where it is absent, and
        # for a blended one, with a texture and without.
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DCUT -o scene.finish.cut.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DCUT -DROWS -o scene.finish.cut.rows.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DSHEER -o scene.finish.sheer.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DSHEER -DROWS -o scene.finish.sheer.rows.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DBARE -DSHEER -o scene.finish.bare.sheer.frag.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DFINISH -DBARE -DSHEER -DROWS -o scene.finish.bare.sheer.rows.frag.spv "$src" ;;
    esac
    # A cut-out's shadow: the shadow's vertex stages handing on the
    # texture coordinates its fragment stage cuts by.
    case $src in shadow.vert)
        "$glslang" --quiet -V --target-env vulkan1.0 -DCUT -o shadow.cut.vert.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DCUT -DROWS -o shadow.cut.rows.vert.spv "$src"
        "$glslang" --quiet -V --target-env vulkan1.0 -DCUT -DSKIN -o shadow.cut.skin.vert.spv "$src" ;;
    esac
    # The same vertex stage for a skinned mesh: each vertex moved by its joints.
    case $src in *.vert)
        "$glslang" --quiet -V --target-env vulkan1.0 -DSKIN -o "${src%.*}.skin.vert.spv" "$src" ;;
    esac
done
# Step 1.4 Visibility Buffer raster & tile-classified compute shading shaders.
"$glslang" --quiet -V --target-env vulkan1.0 -o vis.vert.spv vis.vert
"$glslang" --quiet -V --target-env vulkan1.0 -DROWS -o vis.rows.vert.spv vis.vert
"$glslang" --quiet -V --target-env vulkan1.0 -DCUT -o vis.cut.vert.spv vis.vert
"$glslang" --quiet -V --target-env vulkan1.0 -DCUT -DROWS -o vis.cut.rows.vert.spv vis.vert
"$glslang" --quiet -V --target-env vulkan1.0 -o vis.frag.spv vis.frag
"$glslang" --quiet -V --target-env vulkan1.0 -DCUT -o vis.cut.frag.spv vis.frag
"$glslang" --quiet -V --target-env vulkan1.0 -o vis_classify.comp.spv vis_classify.comp
"$glslang" --quiet -V --target-env vulkan1.2 -DCLASS_PLAIN -o vis_shade.plain.comp.spv vis_shade.comp
"$glslang" --quiet -V --target-env vulkan1.2 -DCLASS_BARE -o vis_shade.bare.comp.spv vis_shade.comp
"$glslang" --quiet -V --target-env vulkan1.2 -DCLASS_FINISH -o vis_shade.finish.comp.spv vis_shade.comp
# A game's own surface stage, for the tests: the scene's fragment stage with
# the cooker's toon ramp after it, as the cooker builds a title's.
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cat scene.frag ../../ludus-cook/fixtures/toon.surface.glsl >"$stage/toon.frag"
"$glslang" --quiet -V --target-env vulkan1.0 -DSURFACE -o toon.surface.spv "$stage/toon.frag"
[ "${PROBE:-0}" = 1 ] || exit 0
for part in 1 2 3 4 5 6 7; do
    mkdir -p "probe/$part"
    probed() { # output flags...
        out=$1
        shift
        "$glslang" --quiet -V --target-env vulkan1.0 "-DLEFT_OUT=$part" "$@" -o "probe/$part/$out" scene.frag
    }
    probed scene.frag.spv
    probed scene.rows.frag.spv -DROWS
    for kind in "" .bare .cut .sheer .bare.sheer; do
        case $kind in
        "") set -- ;;
        .bare) set -- -DBARE ;;
        .cut) set -- -DCUT ;;
        .sheer) set -- -DSHEER ;;
        *) set -- -DBARE -DSHEER ;;
        esac
        probed "scene.finish$kind.frag.spv" -DFINISH "$@"
        probed "scene.finish$kind.rows.frag.spv" -DFINISH "$@" -DROWS
    done
done
