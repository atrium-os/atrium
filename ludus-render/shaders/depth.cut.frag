#version 450
// A cut-out finish's depth pre-pass: no depth where the surface is absent,
// matching `scene.*.vert` (st at location 1) and `scene.finish.cut.frag`
// (`base` at set 1 binding 0, `m.sheer` at set 3 binding 0).
layout(set = 1, binding = 0) uniform sampler2D base;
layout(set = 3, binding = 0) uniform Finish {
    vec4 numbers;
    vec4 emissive;
    vec4 sheer;
    vec4 named;
} m;
layout(location = 1) in vec2 st;
void main() {
    if (m.sheer.x * textureLod(base, st, 0.0).a < m.sheer.y) {
        discard;
    }
}
