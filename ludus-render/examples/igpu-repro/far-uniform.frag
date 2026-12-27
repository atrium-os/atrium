#version 450
// The gfx1036 back end refuses this: "GLOBAL_LOAD_B128 offset 12288
// (GFX10.3 global offsets are 12-bit signed)". The construct is an
// array read by a computed index where the array starts past the
// offset range in its uniform block; a fixed field out there is taken.
// scene.frag's light table has its spot maps' transforms, indexed by
// the map's number, after 12,288 bytes of rows.
//   glslangValidator -V --target-env vulkan1.0 -o far-uniform.frag.spv far-uniform.frag
layout(location = 0) in vec4 a;
layout(location = 0) out vec4 o;
layout(set = 0, binding = 2) uniform Lamps {
    vec4 rows[768];
    mat4 map_from_rel[4];
} lamps;
void main() {
    int which = int(a.x);
    o = lamps.map_from_rel[which] * a;
}
