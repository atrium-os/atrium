#version 450
// A cut-out's shadow: no depth where the surface is absent, by the test
// the scene's stage cuts its colour by (`opacity` in the reference).
layout(push_constant) uniform Draw {
    mat4 clip_from_mesh;
    // x: how much of the surface is there; y: its cutoff.
    vec4 sheer;
} d;
layout(set = 1, binding = 0) uniform sampler2D base;
layout(location = 0) in vec2 st;
void main() {
    if (d.sheer.x * textureLod(base, st, 0.0).a < d.sheer.y) {
        discard;
    }
}
